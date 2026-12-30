use egui::{self, RichText};
use fix_dict::Version;
use fixtester_desktop::design::{field, panel, space};
use fixtester_desktop::model::templates::{
    COMMON_ORDER_TAG_SPECS, HANDL_INST_OPTIONS, ORDER_TYPE_OPTIONS, OrderTagSpec, OrderTemplate,
    SECURITY_ID_SOURCE_OPTIONS, TICKET_SIDES, TIF_OPTIONS, apply_common_order_defaults,
};
use fixtester_desktop::model::{Order, OrderKind, OrderValues};
use fixtester_desktop::status::{self, is_sell_side};
use fixtester_desktop::transport::Send;

use super::{OrderDraft, OrderPanelMode, PresetInput, Workspace, additional};
use crate::ui::kit::{self, Tone};
use crate::ui::theme::{self, Palette};

impl Workspace {
    pub(super) fn order_dialog(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) -> bool {
        let kind = draft.order.kind;
        // A ticket field gives up focus when Enter is pressed, so read the focus first.
        let focus = ui.memory(egui::Memory::focused);
        self.order_header_bar(ui, draft);
        if kind != OrderKind::Cancel {
            match draft.panel {
                OrderPanelMode::Customize => self.customize_fields_panel(ui, draft.version),
                OrderPanelMode::SaveTemplate if kind == OrderKind::New => {
                    self.save_template_inline(ui, draft);
                }
                OrderPanelMode::SaveTemplate | OrderPanelMode::None => {}
            }
        }
        ui.add_space(space::SM);
        egui::ScrollArea::vertical()
            .id_salt("order-ticket-scroll")
            .auto_shrink([false, true])
            .max_height((ui.ctx().content_rect().height() - 280.0).clamp(180.0, 440.0))
            .show(ui, |ui| {
                self.order_ticket_body(ui, draft);
            });
        let p = self.palette();
        wire_preview_box(ui, &draft.order, draft.version, &draft.additional, &p);
        self.order_submit_row(ui, draft, focus)
    }

    fn order_ticket_body(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let kind = draft.order.kind;
        if kind != OrderKind::New {
            self.order_reference_row(ui, draft);
        }
        self.order_action_instrument_card(ui, draft);
        ui.add_space(space::SM);
        self.order_sizing_pricing_card(ui, draft);
        if kind != OrderKind::Cancel {
            ui.add_space(space::SM);
            self.order_routing_optional_card(ui, draft);
        }
        if !draft.order.carried().is_empty() {
            ui.add_space(space::SM);
            egui::CollapsingHeader::new(format!(
                "Carried FIX fields ({})",
                draft.order.carried().len()
            ))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(panel::XS)
                    .show(ui, |ui| {
                        for (tag, value) in draft.order.carried() {
                            ui.monospace(format!("{tag}={value}"));
                        }
                    });
            });
        }
        ui.add_space(space::XS);
        additional::show(ui, &mut draft.additional, &mut self.notice);
        draft.focus = false;
    }

    fn order_header_bar(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let p = self.palette();
        let kind = draft.order.kind;
        ui.horizontal_wrapped(|ui| {
            kit::badge(ui, &p, Tone::Accent, draft.version.begin_string());
            let msg_badge = match kind {
                OrderKind::New => "35=D",
                OrderKind::Replace => "35=G",
                OrderKind::Cancel => "35=F",
            };
            kit::badge(ui, &p, Tone::Info, msg_badge);
            if kind == OrderKind::New {
                self.order_template_picker(ui, draft, &p);
            }
            if kind != OrderKind::Cancel {
                if ui
                    .button("Fill defaults")
                    .on_hover_text(
                        "Populate standard FIX QA defaults (21, 22, 48, 1, 15, 100, 167, 207, 63, 528/47) for blank fields",
                    )
                    .clicked()
                {
                    apply_common_order_defaults(draft.version, &mut draft.order.values);
                    draft.recalled_symbol.clone_from(&draft.order.values.symbol);
                    draft.handl_inst_input = super::handl_inst_input(&draft.order.values);
                    draft.id_source_input = super::id_source_input(&draft.order.values);
                }
                let customize_on = draft.panel == OrderPanelMode::Customize;
                if ui
                    .selectable_label(customize_on, "Customize fields")
                    .on_hover_text("Show or hide common optional FIX tags")
                    .clicked()
                {
                    draft.panel = if customize_on {
                        OrderPanelMode::None
                    } else {
                        OrderPanelMode::Customize
                    };
                }
            }
            if kind == OrderKind::New {
                let save_on = draft.panel == OrderPanelMode::SaveTemplate;
                if ui.selectable_label(save_on, "Save template").clicked() {
                    toggle_save_template_panel(draft);
                }
            }
        });
    }

    fn order_template_picker(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft, p: &Palette) {
        let mut chosen: Option<OrderTemplate> = None;
        egui::ComboBox::from_id_salt("order-template-picker")
            .selected_text(if draft.template_name.is_empty() {
                "Template: Recalled defaults"
            } else {
                draft.template_name.as_str()
            })
            .width(field::LG)
            .show_ui(ui, |ui| {
                if self.order_templates.is_empty() {
                    ui.label(
                        RichText::new("No saved templates yet")
                            .small()
                            .color(p.muted),
                    );
                }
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
            apply_order_template(draft, tpl);
            self.notice.clear();
        }
    }

    fn customize_fields_panel(&mut self, ui: &mut egui::Ui, version: Version) {
        let p = self.palette();
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Toggle common optional FIX tags shown in New Order & Replace:")
                    .small()
                    .color(p.muted),
            );
            let specs: Vec<&OrderTagSpec> = COMMON_ORDER_TAG_SPECS
                .iter()
                .filter(|spec| spec.supported_in(version))
                .collect();
            let mut changed = false;
            egui::Grid::new("customize-fields-grid")
                .num_columns(3)
                .spacing([space::LG, space::SM])
                .show(ui, |ui| {
                    for row in specs.chunks(3) {
                        for spec in row {
                            let mut shown = self.layout.visible_optional_tags.contains(&spec.tag);
                            if ui
                                .checkbox(&mut shown, format!("{} ({})", spec.label, spec.tag))
                                .on_hover_text(spec.hint)
                                .changed()
                            {
                                if shown {
                                    self.layout.visible_optional_tags.push(spec.tag);
                                } else {
                                    self.layout.visible_optional_tags.retain(|t| *t != spec.tag);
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
                    .desired_width(field::LG)
                    .char_limit(64)
                    .hint_text("e.g. AAPL DMA Limit Day"),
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

    fn order_reference_row(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let kind = draft.order.kind;
        let p = self.palette();
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if draft.selected_reference {
                    ui.label(
                        RichText::new("OrigClOrdID (read-only)")
                            .small()
                            .color(p.muted),
                    );
                    ui.monospace(RichText::new(&draft.order.original).strong());
                    if ui
                        .small_button("Edit 41")
                        .on_hover_text(
                            "Unlock OrigClOrdID (41) in place without clearing the copied fields",
                        )
                        .clicked()
                    {
                        draft.selected_reference = false;
                        self.notice.clear();
                    }
                    if ui.link("Enter original details manually").clicked() {
                        draft.order = Order::new(kind, OrderValues::default(), String::new());
                        draft.selected_reference = false;
                        draft.handl_inst_input = PresetInput::Preset;
                        draft.id_source_input = PresetInput::Preset;
                        self.notice.clear();
                    }
                } else {
                    let lbl = ui.label("OrigClOrdID");
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.order.original)
                            .desired_width(field::XL)
                            .char_limit(128)
                            .hint_text("Tag 41 · Original ClOrdID"),
                    )
                    .labelled_by(lbl.id);
                }
            });
        });
        ui.add_space(space::SM);
    }

    fn order_action_instrument_card(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let p = self.palette();
        let kind = draft.order.kind;
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                side_pills(ui, &mut draft.order.values.side, &p);
                if kind != OrderKind::Cancel {
                    ui.separator();
                    code_dropdown(
                        ui,
                        "order-type",
                        "Type",
                        &mut draft.order.values.order_type,
                        ORDER_TYPE_OPTIONS,
                    );
                }
            });
            if kind != OrderKind::Cancel {
                ui.add_space(space::SM);
                handl_inst_bar(ui, &mut draft.order.values, &mut draft.handl_inst_input);
            }
            ui.add_space(space::SM);
            self.order_symbology_row(ui, draft);
        });
    }

    fn order_symbology_row(&mut self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let kind = draft.order.kind;
        ui.horizontal_wrapped(|ui| {
            let sym_lbl = ui.label("Symbol");
            let symbol = ui
                .add(
                    egui::TextEdit::singleline(&mut draft.order.values.symbol)
                        .desired_width(field::MD)
                        .char_limit(64)
                        .hint_text("55 · AAPL"),
                )
                .labelled_by(sym_lbl.id);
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
                        Ok(Some(saved)) => {
                            draft.order.values = saved;
                            draft.handl_inst_input = super::handl_inst_input(&draft.order.values);
                            draft.id_source_input = super::id_source_input(&draft.order.values);
                        }
                        Ok(None) => draft.order.values.price.clear(),
                        Err(error) => self.notice = error.to_string(),
                    }
                }
            }
            if kind != OrderKind::Cancel {
                ui.add_space(space::SM);
                let sec_lbl = ui.label("SecurityID (48)");
                let sec_id = draft.order.values.optional.entry(48).or_default();
                ui.add(
                    egui::TextEdit::singleline(sec_id)
                        .desired_width(field::MD)
                        .char_limit(64)
                        .hint_text("ISIN / RIC / SEDOL"),
                )
                .labelled_by(sec_lbl.id);
                ui.add_space(space::SM);
                id_source_picker(ui, draft);
            }
        });
    }

    fn order_sizing_pricing_card(&self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let p = self.palette();
        let kind = draft.order.kind;
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let qty_lbl = ui.label("Quantity");
                ui.add(
                    egui::TextEdit::singleline(&mut draft.order.values.quantity)
                        .desired_width(field::SM)
                        .char_limit(24)
                        .hint_text("38 · Qty"),
                )
                .labelled_by(qty_lbl.id);
                if kind != OrderKind::Cancel {
                    pricing_inline(ui, draft);
                }
            });
            if kind != OrderKind::Cancel {
                ui.add_space(space::SM);
                tif_inline(ui, draft.version, &mut draft.order.values);
            }
        });
    }

    fn order_routing_optional_card(&self, ui: &mut egui::Ui, draft: &mut OrderDraft) {
        let p = self.palette();
        let carried_customer = draft
            .order
            .carried()
            .iter()
            .any(|(tag, _)| matches!(*tag, 109 | 453));
        let show_customer = draft.order.kind == OrderKind::New || !carried_customer;
        let visible_specs: Vec<&OrderTagSpec> = COMMON_ORDER_TAG_SPECS
            .iter()
            .filter(|spec| {
                let populated = draft
                    .order
                    .values
                    .optional
                    .get(&spec.tag)
                    .is_some_and(|v| !v.trim().is_empty());
                (spec.supported_in(draft.version)
                    && self.layout.visible_optional_tags.contains(&spec.tag))
                    || populated
            })
            .collect();
        if !show_customer && visible_specs.is_empty() {
            return;
        }
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if show_customer {
                customer_inline(ui, draft.version, &mut draft.order.values.customer);
                if !visible_specs.is_empty() {
                    ui.add_space(space::SM);
                }
            }
            if !visible_specs.is_empty() {
                optional_tags_grid(ui, draft, &visible_specs);
            }
        });
    }

    fn order_submit_row(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut OrderDraft,
        focus: Option<egui::Id>,
    ) -> bool {
        let p = self.palette();
        ui.add_space(space::SM);
        let is_sell = is_sell_side(&draft.order.values.side);
        let side_tone = if is_sell {
            Tone::Negative
        } else {
            Tone::Positive
        };
        let mut keep_open = true;
        // Enter sends only from a text field of this ticket, not the template name. Enter on
        // a focused button activates that button, and Enter outside the ticket is not ours.
        let in_ticket_field = focus.is_some_and(|id| {
            egui::text_edit::TextEditState::load(ui.ctx(), id).is_some()
                && ui
                    .ctx()
                    .read_response(id)
                    .is_some_and(|field| field.layer_id == ui.layer_id())
        });
        let enter = draft.panel != OrderPanelMode::SaveTemplate
            && in_ticket_field
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        ui.horizontal(|ui| {
            let send = ui.add(kit::tone_button(
                &p,
                side_tone,
                RichText::new("Send").strong(),
            ));
            if send.clicked() || enter {
                let result = draft.order.validate().and_then(|()| {
                    self.queue(
                        draft.id,
                        Send::Order(draft.order.clone()),
                        &draft.additional,
                    )
                });
                match result {
                    Ok(epoch) => {
                        self.persist_order_draft(draft);
                        draft.waiting = Some(epoch);
                        if draft.order.kind == OrderKind::New {
                            self.follow_new_order(draft.id);
                        }
                        self.notice.clear();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
            if draft.order.kind != OrderKind::Cancel {
                ui.checkbox(&mut draft.keep_open, "Keep open")
                    .on_hover_text(
                        "Keep this floating window open after sending for rapid testing",
                    );
            }
            if ui
                .button("Open in Raw FIX")
                .on_hover_text("Open this ticket in the Raw FIX editor for custom/negative testing")
                .clicked()
            {
                let raw_text = draft.order.to_raw_fix(draft.version, &draft.additional);
                self.open_raw_with(
                    raw_text,
                    fixtester_desktop::model::raw::RawFixOptions::default(),
                );
                keep_open = false;
            }
            if ui.button("Close").clicked() {
                keep_open = false;
            }
        });
        keep_open
    }
}

fn apply_order_template(draft: &mut OrderDraft, tpl: OrderTemplate) {
    draft.template_name.clone_from(&tpl.name);
    draft.save_name = tpl.name;
    draft.order.values = tpl.values;
    draft.handl_inst_input = super::handl_inst_input(&draft.order.values);
    draft.id_source_input = super::id_source_input(&draft.order.values);
    draft.recalled_symbol.clone_from(&draft.order.values.symbol);
    draft.additional = tpl.additional;
}

fn toggle_save_template_panel(draft: &mut OrderDraft) {
    if draft.panel == OrderPanelMode::SaveTemplate {
        draft.panel = OrderPanelMode::None;
        return;
    }
    if draft.save_name.is_empty() && !draft.order.values.symbol.is_empty() {
        let (side, _) = status::side(&draft.order.values.side);
        draft.save_name = format!("{} {side}", draft.order.values.symbol);
    }
    draft.panel = OrderPanelMode::SaveTemplate;
}

fn side_pills(ui: &mut egui::Ui, side: &mut String, p: &Palette) {
    ui.label("Side");
    for choice in TICKET_SIDES {
        let (code, (label, tone)) = (choice.key(), choice.status());
        let selected = side == code;
        let hover = format!("54={code} · {label}");
        let btn = if selected {
            kit::tone_button(p, tone, RichText::new(label).strong())
        } else {
            egui::Button::new(RichText::new(label).color(p.muted))
        };
        if ui.add(btn).on_hover_text(hover).clicked() {
            *side = code.into();
        }
    }
}

/// A dropdown over `options` of `(code, label, hover)`, as the kit rule asks for OrdType and
/// TIF.
fn code_dropdown(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    value: &mut String,
    options: &[(&str, &str, &str)],
) {
    let name = ui.label(label);
    let shown = options
        .iter()
        .find(|(code, ..)| value == code)
        .map_or(value.clone(), |(_, text, _)| (*text).to_owned());
    egui::ComboBox::from_id_salt(id)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            for &(code, text, hover) in options {
                if ui
                    .selectable_label(value == code, text)
                    .on_hover_text(hover)
                    .clicked()
                {
                    *value = code.into();
                }
            }
        })
        .response
        .labelled_by(name.id);
}

fn handl_inst_bar(ui: &mut egui::Ui, values: &mut OrderValues, mode: &mut PresetInput) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Handling inst (21)");
        let current = values
            .optional
            .get(&21)
            .map_or_default(|val| val.trim().to_owned());
        for &(code, label, hover) in HANDL_INST_OPTIONS {
            let selected = *mode == PresetInput::Preset && current == code;
            if ui
                .selectable_label(selected, label)
                .on_hover_text(hover)
                .clicked()
            {
                *mode = PresetInput::Preset;
                if code.is_empty() {
                    values.optional.remove(&21);
                } else {
                    values.optional.insert(21, code.into());
                }
            }
        }
        if ui
            .selectable_label(*mode == PresetInput::Custom, "Custom")
            .on_hover_text("Enter a custom FIX tag 21 (HandlInst) value")
            .clicked()
        {
            *mode = PresetInput::Custom;
        }
        if *mode == PresetInput::Custom {
            let entry = values.optional.entry(21).or_default();
            let lbl = ui.label("Custom HandlInst (21)");
            ui.add(
                egui::TextEdit::singleline(entry)
                    .desired_width(field::SM)
                    .char_limit(16)
                    .hint_text("Tag 21"),
            )
            .labelled_by(lbl.id);
        }
    });
}

fn id_source_picker(ui: &mut egui::Ui, draft: &mut OrderDraft) {
    let label = if draft.version == Version::Fix42 {
        "IDSource (22)"
    } else {
        "SecurityIDSource (22)"
    };
    ui.label(label);
    let current = draft
        .order
        .values
        .optional
        .get(&22)
        .map_or_default(|val| val.trim().to_owned());
    let selected_text = if draft.id_source_input == PresetInput::Custom {
        "Custom"
    } else {
        SECURITY_ID_SOURCE_OPTIONS
            .iter()
            .find(|&&(code, _, _)| code == current)
            .map_or("Custom", |&(_, name, _)| name)
    };
    egui::ComboBox::from_id_salt("order-id-source-22")
        .selected_text(selected_text)
        .width(field::MD)
        .show_ui(ui, |ui| {
            for &(code, name, hover) in SECURITY_ID_SOURCE_OPTIONS {
                if draft.version == Version::Fix42 && code == "A" {
                    continue;
                }
                let selected = draft.id_source_input == PresetInput::Preset && current == code;
                if ui
                    .selectable_label(selected, name)
                    .on_hover_text(hover)
                    .clicked()
                {
                    draft.id_source_input = PresetInput::Preset;
                    if code.is_empty() {
                        draft.order.values.optional.remove(&22);
                    } else {
                        draft.order.values.optional.insert(22, code.into());
                    }
                }
            }
            if ui
                .selectable_label(draft.id_source_input == PresetInput::Custom, "Custom")
                .clicked()
            {
                draft.id_source_input = PresetInput::Custom;
            }
        });
    if draft.id_source_input == PresetInput::Custom {
        let entry = draft.order.values.optional.entry(22).or_default();
        let lbl = ui.label("Custom IDSource (22)");
        ui.add(
            egui::TextEdit::singleline(entry)
                .desired_width(field::SM)
                .char_limit(16)
                .hint_text("22"),
        )
        .labelled_by(lbl.id);
    }
}

fn pricing_inline(ui: &mut egui::Ui, draft: &mut OrderDraft) {
    let ot = draft.order.values.order_type.as_str();
    if matches!(ot, "" | "2" | "4" | "P") {
        ui.add_space(space::MD);
        let lbl = ui.label("Limit price");
        let hint = if ot == "P" {
            "44 · Optional cap"
        } else {
            "44 · Price"
        };
        let price = ui
            .add(
                egui::TextEdit::singleline(&mut draft.order.values.price)
                    .desired_width(field::MD)
                    .char_limit(24)
                    .hint_text(hint),
            )
            .labelled_by(lbl.id);
        if draft.focus && draft.order.kind == OrderKind::Replace && !draft.order.original.is_empty()
        {
            price.request_focus();
        }
    }
    if matches!(ot, "3" | "4") {
        ui.add_space(space::MD);
        let lbl = ui.label("Stop price");
        ui.add(
            egui::TextEdit::singleline(&mut draft.order.values.stop_price)
                .desired_width(field::MD)
                .char_limit(24)
                .hint_text("99 · StopPx"),
        )
        .labelled_by(lbl.id);
    }
    if ot == "P" {
        ui.add_space(space::MD);
        let lbl = ui.label("PegOffset (211)");
        let offset = draft.order.values.optional.entry(211).or_default();
        ui.add(
            egui::TextEdit::singleline(offset)
                .desired_width(field::SM)
                .char_limit(24)
                .hint_text("e.g. 0.01"),
        )
        .labelled_by(lbl.id);
    }
}

fn tif_inline(ui: &mut egui::Ui, version: Version, values: &mut OrderValues) {
    ui.horizontal_wrapped(|ui| {
        let tifs: Vec<_> = TIF_OPTIONS
            .iter()
            .copied()
            .filter(|(code, ..)| version != Version::Fix42 || *code != "7")
            .collect();
        code_dropdown(
            ui,
            "order-tif",
            "Time in force",
            &mut values.time_in_force,
            &tifs,
        );
    });
    if values.time_in_force == "6" {
        ui.add_space(space::XS);
        ui.horizontal_wrapped(|ui| {
            let lbl = ui.label("ExpireDate (432)");
            ui.add(
                egui::TextEdit::singleline(&mut values.expire_date)
                    .desired_width(field::MD)
                    .char_limit(8)
                    .hint_text("YYYYMMDD"),
            )
            .labelled_by(lbl.id);
            ui.add_space(space::MD);
            let time_lbl = ui.label("ExpireTime (126)");
            let exp_time = values.optional.entry(126).or_default();
            ui.add(
                egui::TextEdit::singleline(exp_time)
                    .desired_width(field::LG)
                    .char_limit(24)
                    .hint_text("YYYYMMDD-HH:MM:SS"),
            )
            .labelled_by(time_lbl.id);
        });
    }
}

fn customer_inline(ui: &mut egui::Ui, version: Version, value: &mut String) {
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
    ui.horizontal(|ui| {
        let label = ui.label("Customer");
        ui.add(
            egui::TextEdit::singleline(value)
                .desired_width(field::XL)
                .char_limit(64)
                .hint_text(hint),
        )
        .labelled_by(label.id)
        .on_hover_text(hover);
    });
}

fn optional_tags_grid(ui: &mut egui::Ui, draft: &mut OrderDraft, specs: &[&OrderTagSpec]) {
    egui::Grid::new("order-optional")
        .num_columns(4)
        .spacing([space::MD, space::SM])
        .show(ui, |ui| {
            for pair in specs.chunks(2) {
                for spec in pair {
                    optional_tag_cell(ui, draft.version, &mut draft.order.values, spec);
                }
                ui.end_row();
            }
        });
}

fn optional_tag_cell(
    ui: &mut egui::Ui,
    version: Version,
    values: &mut OrderValues,
    spec: &OrderTagSpec,
) {
    let field_def = version.dictionary().field(spec.tag);
    let lbl = ui
        .label(format!("{} ({})", spec.label, spec.tag))
        .on_hover_text(spec.hint);
    ui.horizontal(|ui| {
        let entry = values.optional.entry(spec.tag).or_default();
        ui.add(
            egui::TextEdit::singleline(entry)
                .desired_width(if spec.presets.is_empty() {
                    135.0
                } else {
                    102.0
                })
                .char_limit(128)
                .hint_text(spec.hint),
        )
        .labelled_by(lbl.id);
        if !spec.presets.is_empty() {
            ui.menu_button("Presets", |ui| {
                if ui.button("Clear").clicked() {
                    entry.clear();
                    ui.close();
                }
                for &(code, desc) in spec.presets {
                    if field_def.is_some_and(|def| !def.accepts_value(code)) {
                        continue;
                    }
                    if ui.button(desc).clicked() {
                        *entry = code.into();
                        ui.close();
                    }
                }
            });
        }
    });
}

fn wire_preview_box(
    ui: &mut egui::Ui,
    order: &Order,
    version: Version,
    additional: &str,
    p: &Palette,
) {
    ui.add_space(space::SM);
    let preview = order.wire_preview(version, additional);
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(preview).monospace().small().color(p.muted));
    });
}
