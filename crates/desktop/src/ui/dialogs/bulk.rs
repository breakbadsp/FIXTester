use std::collections::BTreeSet;

use egui::{self, Key, Modifiers, RichText};
use fixtester_desktop::design::{field as width, panel, space};
use fixtester_desktop::model::bulk::{
    self, BulkAction, BulkPlan, PriceMode, QtyMode, ReplaceTicket, Step,
};

use super::super::Workspace;
use super::super::kit::{self, ButtonKind};
use super::super::theme::Palette;
use super::submit;

pub(in crate::ui) struct BulkReplaceDraft {
    pub(in crate::ui) id: i64,
    /// "selected" or "all": the scope named on the button that opened the ticket.
    pub(in crate::ui) scope: &'static str,
    pub(in crate::ui) targets: BTreeSet<String>,
    pub(in crate::ui) ticket: ReplaceTicket,
}

pub(in crate::ui) struct CancelAllDraft {
    pub(in crate::ui) id: i64,
    pub(in crate::ui) session: String,
    pub(in crate::ui) targets: BTreeSet<String>,
}

impl Workspace {
    /// The bulk Replace ticket with a live preview. Returns false to close.
    pub(super) fn bulk_replace_dialog(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut BulkReplaceDraft,
    ) -> bool {
        let p = self.palette();
        ticket_fields(ui, &p, &mut draft.ticket);
        let action = BulkAction::Replace(draft.ticket.clone());
        let plan = bulk::plan(&self.order_book, &draft.targets, &action);
        ui.add_space(space::MD);
        preview(ui, &p, &plan);
        let count = plan.steps().count();
        ui.label(
            RichText::new(format!(
                "{count} of {} {} orders get a Replace (35=G).",
                plan.rows.len(),
                draft.scope
            ))
            .small()
            .color(p.muted),
        );
        match submit(ui, &p, "Send") {
            Some(true) => {
                if let Some(saved) = self.profiles.iter().find(|s| s.id == draft.id).cloned() {
                    self.run_bulk(&saved, &draft.targets, &action);
                }
                false
            }
            Some(false) => false,
            None => true,
        }
    }

    /// One confirmation for Cancel all. Enter confirms; Esc closes. Returns false to close.
    pub(super) fn cancel_all_dialog(&mut self, ui: &mut egui::Ui, draft: &CancelAllDraft) -> bool {
        let p = self.palette();
        let count = bulk::eligible_count(&self.order_book, &draft.targets);
        ui.label(format!(
            "Send an Order Cancel Request (35=F) for each of the {count} open orders in session {}?",
            draft.session
        ));
        ui.add_space(space::MD);
        let enter = ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        let (confirm, close) = ui
            .horizontal(|ui| {
                let confirm = ui
                    .add(kit::button(
                        &p,
                        ButtonKind::Destructive,
                        RichText::new(format!("Cancel {count} orders")).strong(),
                    ))
                    .clicked();
                (confirm, ui.button("Close").clicked())
            })
            .inner;
        if confirm || enter {
            if let Some(saved) = self.profiles.iter().find(|s| s.id == draft.id).cloned() {
                self.run_bulk(&saved, &draft.targets, &BulkAction::Cancel);
            }
            return false;
        }
        !close
    }
}

fn ticket_fields(ui: &mut egui::Ui, p: &Palette, ticket: &mut ReplaceTicket) {
    egui::Grid::new("bulk-replace")
        .num_columns(3)
        .spacing([space::LG, space::MD])
        .show(ui, |ui| {
            let label = ui.label("New price");
            kit::segmented(
                ui,
                p,
                &mut ticket.price_mode,
                &PriceMode::ALL.map(|m| (m, m.label())),
            );
            ui.add(
                egui::TextEdit::singleline(&mut ticket.price)
                    .hint_text("no change")
                    .desired_width(width::MD),
            )
            .labelled_by(label.id);
            ui.end_row();
            let label = ui.label("New qty");
            kit::segmented(
                ui,
                p,
                &mut ticket.qty_mode,
                &QtyMode::ALL.map(|m| (m, m.label())),
            );
            ui.add(
                egui::TextEdit::singleline(&mut ticket.qty)
                    .hint_text("no change")
                    .desired_width(width::MD),
            )
            .labelled_by(label.id);
            ui.end_row();
            let label = ui.label("Tick size");
            ui.label(
                RichText::new("Rounds +/- ticks and +/- % prices")
                    .small()
                    .color(p.muted),
            );
            ui.add(egui::TextEdit::singleline(&mut ticket.tick).desired_width(width::MD))
                .labelled_by(label.id);
            ui.end_row();
        });
}

/// One row for each targeted order: old -> new price and qty, or the skip reason.
fn preview(ui: &mut egui::Ui, p: &Palette, plan: &BulkPlan) {
    egui::ScrollArea::vertical()
        .id_salt("bulk-replace-preview")
        .max_height(panel::SM)
        .show(ui, |ui| {
            egui::Grid::new("bulk-replace-rows")
                .num_columns(5)
                .striped(true)
                .spacing([space::LG, space::XS])
                .show(ui, |ui| {
                    for heading in ["ClOrdID", "Symbol", "Price", "Qty", "Result"] {
                        ui.label(RichText::new(heading).small().color(p.muted));
                    }
                    ui.end_row();
                    for row in &plan.rows {
                        ui.monospace(&row.cl_ord_id);
                        ui.monospace(&row.symbol);
                        let (price, qty, result) = match &row.outcome {
                            Ok(Step::Replace { price, qty }) => {
                                (price.as_deref(), qty.as_deref(), Ok("Replace"))
                            }
                            Ok(Step::Cancel { .. }) => (None, None, Ok("Cancel")),
                            Err(reason) => (None, None, Err(reason.label())),
                        };
                        ui.monospace(change_text(&row.old_price, price));
                        ui.monospace(change_text(&row.old_qty, qty));
                        match result {
                            Ok(text) => kit::badge(ui, p, kit::Tone::Accent, text),
                            Err(text) => kit::badge(ui, p, kit::Tone::Warning, text),
                        }
                        ui.end_row();
                    }
                });
        });
}

fn change_text(old: &str, new: Option<&str>) -> String {
    new.map_or_else(|| old.to_owned(), |new| format!("{old} -> {new}"))
}
