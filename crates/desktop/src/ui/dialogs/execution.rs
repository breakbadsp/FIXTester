use std::collections::BTreeSet;

use egui::RichText;
use fixtester_desktop::design::{field as field_w, panel, space};
use fixtester_desktop::dialect::Dialect;
use fixtester_desktop::model::{
    TEXT_MAX,
    execution::{ALL_ACTIONS, Action, Context, OrderCalculationBase, Report, Source},
    raw::RawFixOptions,
};
use fixtester_desktop::store::{Entry, Filter};
use fixtester_desktop::transport::Send;

use super::{Dialog, Workspace, additional, field, submit};

pub(in crate::ui) struct ExecutionSelection {
    pub(in crate::ui) entry: Entry,
    pub(in crate::ui) child: Option<usize>,
    pub(in crate::ui) action: Action,
}

pub(in crate::ui) struct ExecutionDraft {
    pub(super) id: i64,
    pub(super) waiting: Option<u64>,
    report: Report,
    additional: String,
    calc_base: OrderCalculationBase,
    manually_edited: BTreeSet<u32>,
    additional_edited: bool,
    symbol: String,
    summary_hint: Option<String>,
}

pub(in crate::ui) fn menu(
    ui: &mut egui::Ui,
    dialect: Dialect,
    row: &Entry,
) -> Option<ExecutionSelection> {
    let context = match Context::read(dialect, row) {
        Ok(context) => context,
        Err(error) => {
            ui.label(error.to_string());
            return None;
        }
    };
    let source = context.source();
    if source != Source::List {
        return actions(ui, source.actions()).map(|action| ExecutionSelection {
            entry: row.clone(),
            child: None,
            action,
        });
    }
    ui.label("Select a list order");
    let mut choice = None;
    egui::ScrollArea::vertical()
        .max_height(panel::LG)
        .show(ui, |ui| {
            for (index, name) in context.children() {
                if let Some(Some(action)) = ui
                    .menu_button(name, |ui| actions(ui, source.actions()))
                    .inner
                {
                    choice = Some(ExecutionSelection {
                        entry: row.clone(),
                        child: Some(index),
                        action,
                    });
                    ui.close();
                }
            }
        });
    choice
}

fn actions(ui: &mut egui::Ui, recommended: &[Action]) -> Option<Action> {
    let grouped = recommended.iter().any(|action| !action.less_common());
    let mut choice = action_buttons(
        ui,
        recommended
            .iter()
            .copied()
            .filter(|action| !grouped || !action.less_common()),
    );
    let rest: Vec<Action> = ALL_ACTIONS
        .iter()
        .copied()
        .filter(|action| !recommended.contains(action) || (grouped && action.less_common()))
        .collect();
    if !rest.is_empty()
        && let Some(Some(action)) = ui
            .menu_button("More execution actions", |ui| {
                action_buttons(ui, rest.into_iter())
            })
            .inner
    {
        choice = Some(action);
        ui.close();
    }
    choice
}

fn action_buttons(ui: &mut egui::Ui, actions: impl Iterator<Item = Action>) -> Option<Action> {
    let mut choice = None;
    for action in actions {
        if ui.button(action.label()).clicked() {
            choice = Some(action);
            ui.close();
        }
    }
    choice
}

impl Workspace {
    pub(in crate::ui) fn open_execution_for(
        &mut self,
        dialect: Dialect,
        selection: Option<ExecutionSelection>,
    ) {
        let (Some(id), Some(selection)) = (self.selected, selection) else {
            return;
        };
        let history = self
            .store
            .history(id, &Filter::default(), None)
            .unwrap_or_else(|_| self.entries.clone());
        let defaults = self
            .execution_defaults
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let populated = Context::read(dialect, &selection.entry).and_then(|context| {
            Report::draft_populated(
                &context,
                selection.child,
                selection.action,
                &history,
                &defaults,
            )
        });
        match populated {
            Ok(populated) => {
                self.notice.clear();
                self.open_dialog(Dialog::Execution(Box::new(ExecutionDraft {
                    id,
                    waiting: None,
                    report: populated.report,
                    additional: populated.additional,
                    calc_base: populated.calc_base,
                    manually_edited: BTreeSet::new(),
                    additional_edited: false,
                    symbol: populated.symbol,
                    summary_hint: populated.summary_hint,
                })));
            }
            Err(error) => self.notice = error.to_string(),
        }
    }

    pub(super) fn persist_execution_edits(&mut self, draft: &ExecutionDraft) {
        if draft.report.skip_validation {
            return;
        }
        let entry = self.execution_defaults.entry(draft.id).or_default();
        if entry.record_edits(
            &draft.report,
            &draft.additional,
            &draft.symbol,
            &draft.manually_edited,
            draft.additional_edited,
        ) {
            let _ = self.store.save_execution_defaults(draft.id, entry);
        }
    }

    fn persist_execution_sent(&mut self, draft: &ExecutionDraft) {
        if draft.report.skip_validation {
            return;
        }
        let entry = self.execution_defaults.entry(draft.id).or_default();
        entry.record_sent(&draft.report, &draft.additional, &draft.symbol);
        let _ = self.store.save_execution_defaults(draft.id, entry);
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn execution_dialog(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut ExecutionDraft,
    ) -> bool {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            ui.heading(draft.report.action.label());
            ui.checkbox(
                &mut draft.report.skip_validation,
                "Skip FIX validation (negative test)",
            )
            .on_hover_text(
                "Allow invalid quantities, overfills, custom enum codes, and out-of-sequence reports for negative OMS testing",
            );
        });
        let cancel_reject = matches!(
            draft.report.action,
            Action::RejectCancel | Action::RejectReplace
        );
        if cancel_reject {
            ui.label("OrderCancelReject (35=9)");
        } else {
            let exec_id_hint = if !draft.report.value(17).trim().is_empty() {
                format!("Custom ExecID: {}", draft.report.value(17).trim())
            } else if draft.report.action == Action::Status {
                "ExecID: 0".into()
            } else {
                "ExecID assigned on Send".into()
            };
            ui.label(format!(
                "ExecutionReport (35=8) · ExecType (150): {} · {exec_id_hint}",
                draft.report.computed_exec_type()
            ));
        }
        if let Some(hint) = &draft.summary_hint {
            ui.label(RichText::new(hint).small().monospace().color(p.muted));
        }
        if draft.report.skip_validation
            && let Err(warning) = draft.report.validate_strict()
        {
            ui.label(
                RichText::new(format!("Negative test warning: {warning}"))
                    .small()
                    .color(p.warn),
            );
        }
        let mut changed_tags = Vec::new();
        let height = (ui.ctx().content_rect().height() - 190.0).clamp(100.0, 540.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .show(ui, |ui| {
                changed_tags.extend(report_fields(ui, &mut draft.report, false));
                let prev_additional = draft.additional.clone();
                additional::show(ui, &mut draft.additional, &mut self.notice);
                if draft.additional != prev_additional {
                    draft.additional_edited = true;
                }
                egui::CollapsingHeader::new("Additional FIX fields & overrides (17, 150, …)").show(
                    ui,
                    |ui| {
                        changed_tags.extend(report_fields(ui, &mut draft.report, true));
                        if !draft.report.carried_groups().is_empty() {
                            ui.label("Instrument groups from the selected message");
                            for (tag, value) in draft.report.carried_groups() {
                                ui.monospace(format!("{tag}={value}"));
                            }
                        }
                    },
                );
            });
        if !changed_tags.is_empty() {
            let needs_recalc = changed_tags
                .iter()
                .any(|tag| matches!(tag, 14 | 31 | 32 | 38));
            draft.manually_edited.extend(changed_tags);
            if needs_recalc {
                draft
                    .report
                    .recalculate(&draft.calc_base, &draft.manually_edited);
            }
        }
        let mut open_raw = false;
        ui.horizontal(|ui| {
            if ui
                .button("Open in Raw FIX")
                .on_hover_text(
                    "Copy this draft (even if incomplete or invalid) into the Raw FIX editor",
                )
                .clicked()
            {
                open_raw = true;
            }
        });
        if open_raw {
            let raw_text = draft.report.to_raw_fix(&draft.additional);
            let options = RawFixOptions {
                skip_dict_validation: draft.report.skip_validation,
                ..RawFixOptions::default()
            };
            self.open_raw_with(raw_text, options);
            return false;
        }
        match submit(ui, &self.palette(), "Send") {
            Some(false) => return false,
            Some(true) => match draft.report.validate().and_then(|()| {
                self.queue(
                    draft.id,
                    Send::Execution(draft.report.clone()),
                    &draft.additional,
                )
            }) {
                Ok(epoch) => {
                    self.persist_execution_sent(draft);
                    draft.waiting = Some(epoch);
                    self.notice.clear();
                }
                Err(error) => self.notice = error.to_string(),
            },
            None => {}
        }
        true
    }
}

#[allow(clippy::too_many_lines)]
fn report_fields(ui: &mut egui::Ui, report: &mut Report, detail: bool) -> Vec<u32> {
    let dict = report.version().dictionary();
    let free_edit = report.skip_validation;
    let computed_et = report.computed_exec_type();
    let mut changed = Vec::new();
    egui::Grid::new(("execution-fields", detail))
        .num_columns(2)
        .spacing([space::XL, space::SM])
        .show(ui, |ui| {
            for item in report
                .fields_mut()
                .iter_mut()
                .filter(|item| item.detail == detail)
            {
                let label = format!("{} ({})", item.label, item.tag);
                if matches!(item.tag, 39 | 54 | 102 | 103 | 378 | 434)
                    && let Some(def) = dict.field(item.tag)
                    && !def.values.is_empty()
                {
                    let before = item.value.clone();
                    let name = def.values.iter().find(|entry| entry.value == item.value);
                    let caption = name.map_or_else(
                        || {
                            if item.value.is_empty() {
                                "Select a value".to_owned()
                            } else {
                                format!("{} · Custom", item.value)
                            }
                        },
                        |entry| format!("{} · {}", entry.value, entry.name),
                    );
                    let lbl = ui.label(label);
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt(item.tag)
                            .selected_text(caption)
                            .show_ui(ui, |ui| {
                                if !item.required || free_edit {
                                    ui.selectable_value(&mut item.value, String::new(), "None");
                                }
                                for entry in def.values {
                                    ui.selectable_value(
                                        &mut item.value,
                                        entry.value.to_owned(),
                                        format!("{} · {}", entry.value, entry.name),
                                    );
                                }
                            })
                            .response
                            .labelled_by(lbl.id);
                        if free_edit {
                            ui.add(
                                egui::TextEdit::singleline(&mut item.value)
                                    .desired_width(field_w::SM)
                                    .char_limit(32)
                                    .hint_text("Raw"),
                            );
                        }
                    });
                    if item.value != before {
                        changed.push(item.tag);
                    }
                    ui.end_row();
                } else if matches!(item.tag, 17 | 150) {
                    let hint = if item.tag == 17 {
                        "Auto on Send (or enter custom)"
                    } else {
                        &computed_et
                    };
                    let lbl = ui.label(&label);
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut item.value)
                                .desired_width(field_w::XL)
                                .char_limit(TEXT_MAX)
                                .hint_text(hint),
                        )
                        .labelled_by(lbl.id)
                        .changed()
                    {
                        changed.push(item.tag);
                    }
                    ui.end_row();
                } else if field(ui, &label, &mut item.value, TEXT_MAX).changed() {
                    changed.push(item.tag);
                }
            }
        });
    changed
}
