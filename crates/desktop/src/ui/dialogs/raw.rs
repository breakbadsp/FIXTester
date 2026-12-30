use egui::{self, RichText};
use fixtester_desktop::design::{field, panel, space};
use fixtester_desktop::dialect::Dialect;
use fixtester_desktop::model::raw::{
    RAW_PLACEHOLDERS, RAW_SAMPLES, RawDelimiter, RawFieldStatus, RawFixAnalysis, RawFixOptions,
    RawValidationSeverity, analyze_raw_fix, build_raw_application, format_wire_with_delimiter,
    raw_reply_from_wire, sample_raw_fix,
};
use fixtester_desktop::model::{MESSAGE_MAX, now};
use fixtester_desktop::transport::Send;

use super::Workspace;
use crate::ui::kit::{self, ButtonKind, Tone};
use crate::ui::theme::{self, Palette};

pub(in crate::ui) struct RawDraft {
    pub(super) id: i64,
    pub(super) dialect: Dialect,
    pub(super) sender: String,
    pub(super) target: String,
    pub(super) text: String,
    pub(super) options: RawFixOptions,
    pub(super) keep_open: bool,
    pub(super) focus: bool,
    pub(super) waiting: Option<u64>,
}

impl Workspace {
    pub(super) fn raw_dialog(&mut self, ui: &mut egui::Ui, draft: &mut RawDraft) -> bool {
        let p = self.palette();
        let analysis = analyze_raw_fix(
            draft.dialect,
            &draft.sender,
            &draft.target,
            &draft.text,
            &draft.options,
        );
        self.raw_header_bar(ui, draft, &analysis, &p);
        ui.add_space(space::SM);
        raw_controls_bar(ui, draft, &analysis, &p);
        ui.add_space(space::SM);
        raw_input_editor(ui, draft, &p);
        ui.add_space(space::SM);
        if !analysis.issues.is_empty() {
            raw_validation_panel(ui, &analysis, &p);
            ui.add_space(space::SM);
        }
        if !analysis.fields.is_empty() {
            raw_parsed_fields_panel(ui, &analysis, &p);
            ui.add_space(space::SM);
        }
        raw_wire_preview(ui, &analysis, &p);
        self.raw_submit_row(ui, draft, &analysis, &p)
    }

    #[allow(clippy::too_many_lines)]
    fn raw_header_bar(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut RawDraft,
        analysis: &RawFixAnalysis,
        p: &Palette,
    ) {
        ui.horizontal_wrapped(|ui| {
            kit::badge(ui, p, Tone::Accent, draft.dialect.begin_string());
            let msg_badge = match (&analysis.msg_type, &analysis.msg_name) {
                (Some(kind), Some(name)) => format!("35={kind} · {name}"),
                (Some(kind), None) => format!("35={kind} · Custom"),
                (None, _) => "35=? · Missing".into(),
            };
            let msg_tone = if analysis.msg_type.is_some() {
                Tone::Info
            } else {
                Tone::Negative
            };
            kit::badge(ui, p, msg_tone, &msg_badge);
            validation_status_pill(ui, analysis, p);
            ui.separator();
            // The samples have the standard meaning of their tags.
            if draft.dialect.standard_orders() {
                for (label, kind) in [("Sample D", "D"), ("Sample 8", "8")] {
                    if ui.small_button(label).clicked() {
                        draft.options.delimiter = RawDelimiter::Pipe;
                        draft.text = sample_raw_fix(draft.dialect.version(), kind);
                        self.notice.clear();
                    }
                }
                ui.menu_button("Samples", |ui| {
                    for &(kind, label) in RAW_SAMPLES {
                        if ui.button(label).clicked() {
                            draft.options.delimiter = RawDelimiter::Pipe;
                            draft.text = sample_raw_fix(draft.dialect.version(), kind);
                            self.notice.clear();
                            ui.close();
                        }
                    }
                });
            }
            let selected_raw = self
                .selected_row
                .and_then(|id| self.history_row(id))
                .map(|row| row.raw.clone());
            if ui
                .add_enabled(
                    selected_raw.is_some(),
                    egui::Button::new("From selected").small(),
                )
                .on_hover_text("Load the currently selected timeline message into the raw editor")
                .clicked()
                && let Some(raw) = &selected_raw
            {
                draft.text = format_wire_with_delimiter(
                    raw,
                    draft.options.delimiter,
                    &draft.options.custom_delimiter,
                );
                self.notice.clear();
            }
            if ui
                .add_enabled(
                    selected_raw.is_some(),
                    egui::Button::new("Reply to selected").small(),
                )
                .on_hover_text(
                    "Build a starter ExecutionReport (Ack / RPLD / CXLD / Status) replying to the selected timeline message",
                )
                .clicked()
                && let Some(raw) = &selected_raw
            {
                draft.text = raw_reply_from_wire(
                    draft.dialect,
                    raw,
                    draft.options.delimiter,
                    &draft.options.custom_delimiter,
                );
                self.notice.clear();
            }
        });
    }

    fn raw_submit_row(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut RawDraft,
        analysis: &RawFixAnalysis,
        p: &Palette,
    ) -> bool {
        ui.add_space(space::SM);
        let mut keep_open_dialog = true;
        ui.horizontal(|ui| {
            let send_btn = if analysis.can_send {
                kit::button(p, ButtonKind::Primary, RichText::new("Send").strong())
            } else {
                egui::Button::new("Send")
            };
            let first_err = analysis
                .issues
                .iter()
                .find(|i| i.severity == RawValidationSeverity::Error)
                .map_or("Fix validation errors before sending.", |i| {
                    i.message.as_str()
                });
            let resp = ui
                .add_enabled(analysis.can_send, send_btn)
                .on_disabled_hover_text(first_err);
            if resp.clicked() {
                let result = build_raw_application(
                    draft.dialect,
                    &draft.sender,
                    &draft.target,
                    &draft.text,
                    &draft.options,
                    now(),
                )
                .and_then(|app| self.queue(draft.id, Send::Tags(app), ""));
                match result {
                    Ok(epoch) => {
                        draft.waiting = Some(epoch);
                        self.notice.clear();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
            if ui.button("Clear").clicked() {
                draft.text.clear();
                self.notice.clear();
            }
            if ui.button("Close").clicked() {
                keep_open_dialog = false;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.checkbox(&mut draft.keep_open, "Keep open")
                    .on_hover_text(
                        "Keep this dialog open after sending to repeat or edit messages",
                    );
            });
        });
        keep_open_dialog
    }
}

fn validation_status_pill(ui: &mut egui::Ui, analysis: &RawFixAnalysis, p: &Palette) {
    let (text, tone) = if analysis.error_count > 0 {
        let noun = if analysis.error_count == 1 {
            "error"
        } else {
            "errors"
        };
        (format!("{} {noun}", analysis.error_count), Tone::Negative)
    } else if analysis.warning_count > 0 {
        let noun = if analysis.warning_count == 1 {
            "warning"
        } else {
            "warnings"
        };
        (
            format!("Valid · {} {noun}", analysis.warning_count),
            Tone::Warning,
        )
    } else {
        (
            format!("Valid · {} tags", analysis.fields.len()),
            Tone::Positive,
        )
    };
    kit::badge(ui, p, tone, &text);
}

#[allow(clippy::too_many_lines)]
fn raw_controls_bar(
    ui: &mut egui::Ui,
    draft: &mut RawDraft,
    analysis: &RawFixAnalysis,
    p: &Palette,
) {
    theme::card_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Delimiter").small().color(p.muted));
            egui::ComboBox::from_id_salt("raw-fix-delimiter")
                .selected_text(draft.options.delimiter.label())
                .width(field::MD)
                .show_ui(ui, |ui| {
                    for delim in RawDelimiter::ALL {
                        ui.selectable_value(&mut draft.options.delimiter, delim, delim.label());
                    }
                });
            if draft.options.delimiter == RawDelimiter::Custom {
                let lbl = ui.label(RichText::new("Custom:").small().color(p.muted));
                ui.add(
                    egui::TextEdit::singleline(&mut draft.options.custom_delimiter)
                        .desired_width(field::SM)
                        .char_limit(8)
                        .hint_text("e.g. ~"),
                )
                .labelled_by(lbl.id);
            }
            if let Some(suggested) = analysis.suggested_delimiter
                && ui
                    .add(
                        kit::button(p, ButtonKind::Secondary, RichText::new(format!("Switch to {}", suggested.label()))
                                .small())
                        .small(),
                    )
                    .clicked()
            {
                draft.options.delimiter = suggested;
            }
        });
        ui.add_space(space::XS);
        ui.horizontal_wrapped(|ui| {
            if draft.dialect.keeps_field(11) {
                ui.checkbox(&mut draft.options.auto_cl_ord_id, "Fresh 11 (ClOrdID)")
                    .on_hover_text("Generate a unique ClOrdID (tag 11) on every send");
            }
            if draft.dialect.keeps_field(17) {
                ui.checkbox(&mut draft.options.auto_exec_id, "Fresh 17 (ExecID)")
                    .on_hover_text("Generate a unique ExecID (tag 17) on every send");
            }
            if draft.dialect.keeps_field(37) {
                ui.checkbox(&mut draft.options.auto_order_id, "Fresh 37 (OrderID)")
                    .on_hover_text(
                        "Generate a unique OrderID (tag 37) on every send (disable when replying to an existing order)",
                    );
            }
            ui.checkbox(&mut draft.options.auto_transact_time, "Auto 60 (TransactTime)")
                .on_hover_text("Stamp tag 60 with current UTC time when required or present");
            ui.checkbox(&mut draft.options.skip_dict_validation, "Skip FIX validation")
                .on_hover_text(
                    "Downgrade dictionary/order errors to warnings for negative OMS testing (syntax checks remain enforced)",
                );
        });
        ui.add_space(space::XS);
        ui.horizontal_wrapped(|ui| {
            let lbl = ui.label(RichText::new("Auto-fresh tags").small().color(p.muted));
            ui.add(
                egui::TextEdit::singleline(&mut draft.options.auto_tags)
                    .desired_width(field::MD)
                    .char_limit(128)
                    .hint_text("e.g. 66, 131, 9001"),
            )
            .labelled_by(lbl.id)
            .on_hover_text(
                "Comma-separated FIX tag numbers to auto-generate unique IDs for on every send",
            );
            ui.menu_button("Insert token", |ui| {
                for &(token, desc) in RAW_PLACEHOLDERS {
                    if ui.button(format!("{token}  ·  {desc}")).clicked() {
                        draft.text.push_str(token);
                        ui.close();
                    }
                }
            });
        });
    });
}

fn raw_input_editor(ui: &mut egui::Ui, draft: &mut RawDraft, p: &Palette) {
    let sep = draft
        .options
        .delimiter
        .display_token(&draft.options.custom_delimiter);
    let label = ui.label(
        RichText::new(format!(
            "Raw FIX message (delimiter: {sep} · session auto-fills 8, 9, 49, 56, 34, 52, 10)"
        ))
        .small()
        .color(p.muted),
    );
    let resp = ui
        .add(
            egui::TextEdit::multiline(&mut draft.text)
                .code_editor()
                .desired_width(f32::INFINITY)
                .desired_rows(6)
                .char_limit(MESSAGE_MAX)
                .hint_text(if draft.dialect.standard_orders() {
                    "35=D|11=RAW-ORD-1|21=1|55=AAPL|54=1|38=100|40=2|44=195.50|59=0"
                } else {
                    "35=…|tag=value|…"
                }),
        )
        .labelled_by(label.id);
    if draft.focus {
        resp.request_focus();
        draft.focus = false;
    }
}

fn raw_validation_panel(ui: &mut egui::Ui, analysis: &RawFixAnalysis, p: &Palette) {
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical()
            .id_salt("raw-fix-validation")
            .max_height(panel::XS)
            .show(ui, |ui| {
                for issue in &analysis.issues {
                    let (prefix, color) = match issue.severity {
                        RawValidationSeverity::Error => ("Error", p.sell_bright),
                        RawValidationSeverity::Warning => ("Warning", p.warn),
                        RawValidationSeverity::Info => ("Info", p.muted),
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(prefix).strong().small().color(color));
                        ui.label(RichText::new(&issue.message).small().color(color));
                    });
                }
            });
    });
}

fn raw_parsed_fields_panel(ui: &mut egui::Ui, analysis: &RawFixAnalysis, p: &Palette) {
    egui::CollapsingHeader::new(format!("Parsed body fields ({})", analysis.fields.len()))
        .default_open(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("raw-fix-parsed-fields")
                .max_height(panel::SM)
                .show(ui, |ui| {
                    egui::Grid::new("raw-fix-fields-grid")
                        .num_columns(4)
                        .striped(true)
                        .spacing([space::LG, space::XS])
                        .show(ui, |ui| {
                            for hdr in ["Tag", "Field", "Value", "Status"] {
                                ui.label(RichText::new(hdr).small().color(p.muted));
                            }
                            ui.end_row();
                            for field in &analysis.fields {
                                let (st_label, st_color) = match field.status {
                                    RawFieldStatus::Ok if field.auto_generated => ("AUTO", p.rx),
                                    RawFieldStatus::Ok => ("OK", p.buy),
                                    RawFieldStatus::Warning => ("WARN", p.warn),
                                    RawFieldStatus::Error => ("ERR", p.sell_bright),
                                };
                                let val_text = match &field.enum_label {
                                    Some(label) => format!("{} ({label})", field.value),
                                    None => field.value.clone(),
                                };
                                ui.label(RichText::new(field.tag.to_string()).monospace().small());
                                ui.label(RichText::new(&field.name).small().color(p.muted));
                                ui.label(RichText::new(val_text).monospace().small().color(
                                    if field.status == RawFieldStatus::Error {
                                        p.sell_bright
                                    } else {
                                        p.text
                                    },
                                ));
                                ui.label(
                                    RichText::new(st_label).monospace().small().color(st_color),
                                );
                                ui.end_row();
                            }
                        });
                });
        });
}

fn raw_wire_preview(ui: &mut egui::Ui, analysis: &RawFixAnalysis, p: &Palette) {
    theme::recessed_frame(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(&analysis.wire_preview)
                .monospace()
                .small()
                .color(p.muted),
        );
    });
}
