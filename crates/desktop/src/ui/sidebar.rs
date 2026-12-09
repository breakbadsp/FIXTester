use std::fmt::Write as _;

use eframe::egui::{self, Color32, RichText};
use fix_session::{Role, State};
use fixtester_desktop::model::SESSIONS_MAX;
use fixtester_desktop::model::templates::{LeftTab, builtin_automation_presets};
use fixtester_desktop::store::Reset;
use fixtester_desktop::transport::Phase;

use super::dialogs::{Dialog, ProfileDraft};
use super::{ACCENT, BUY_GREEN, ERROR_RED, MUTED, WARN_AMBER, Workspace};

impl Workspace {
    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading(RichText::new("FIXTester").size(20.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} / {SESSIONS_MAX}", self.sessions.count()))
                        .color(MUTED)
                        .monospace()
                        .small(),
                );
            });
        });
        ui.add_space(4.0);
        let prev_tab = self.layout.left_tab;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.layout.left_tab, LeftTab::Sessions, "Sessions");
            ui.selectable_value(&mut self.layout.left_tab, LeftTab::Templates, "Templates");
        });
        if prev_tab != self.layout.left_tab {
            self.persist_active_layout();
        }
        ui.separator();
        match self.layout.left_tab {
            LeftTab::Sessions => self.sidebar_sessions(ui),
            LeftTab::Templates => self.sidebar_templates(ui),
        }
    }

    fn sidebar_sessions(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_sized(
                [ui.available_width(), 28.0],
                egui::Button::new("+  Add profile"),
            )
            .clicked()
        {
            self.dialog = Some(Dialog::Profile(ProfileDraft::default()));
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt("profiles")
            .show(ui, |ui| {
                let mut next = None;
                for saved in &self.profiles {
                    let phase = self
                        .sessions
                        .status(saved.id)
                        .map_or(Phase::Stopped, |status| status.phase);
                    let unconfirmed = self
                        .store
                        .checkpoint(saved.id)
                        .is_ok_and(|cp| cp.reset == Reset::Unconfirmed);
                    let auto_on = saved.profile.role == Role::Acceptor
                        && self.automation.get(&saved.id).is_some_and(|s| s.enabled);
                    let errors = self.error_counts.get(&saved.id).copied().unwrap_or(0);
                    if session_card(
                        ui,
                        saved,
                        phase,
                        self.selected == Some(saved.id),
                        unconfirmed,
                        auto_on,
                        errors,
                    ) {
                        next = Some(saved.id);
                    }
                }
                if let Some(id) = next {
                    self.select(id);
                }
            });
    }

    fn sidebar_templates(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("templates-sidebar")
            .show(ui, |ui| {
                self.sidebar_order_templates(ui);
                ui.add_space(8.0);
                ui.separator();
                self.sidebar_automation_presets(ui);
                ui.add_space(8.0);
                ui.separator();
                self.sidebar_saved_layouts(ui);
            });
    }

    fn sidebar_order_templates(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Order templates");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Import").clicked() {
                    self.dialog = Some(Dialog::ImportTemplates(String::new()));
                }
                if ui.small_button("Export").clicked() {
                    self.dialog = Some(Dialog::ExportTemplates(String::new()));
                }
            });
        });
        if self.order_templates.is_empty() {
            ui.label(
                RichText::new("No saved templates yet. Save one from New Order.")
                    .color(MUTED)
                    .small(),
            );
            return;
        }
        let active = self.active();
        let templates = self.order_templates.clone();
        for tpl in &templates {
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.strong(&tpl.name);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(id) = tpl.id
                            && ui
                                .small_button("×")
                                .on_hover_text("Delete template")
                                .clicked()
                        {
                            self.delete_order_template(id);
                        }
                        if ui
                            .add_enabled(active, egui::Button::new("Load").small())
                            .clicked()
                        {
                            self.open_order_template(tpl);
                        }
                    });
                });
                let side = if tpl.values.side == "2" {
                    "SELL"
                } else {
                    "BUY"
                };
                let meta = format!(
                    "{side} {} {} {}",
                    tpl.values.quantity, tpl.values.symbol, tpl.values.price
                );
                ui.label(RichText::new(meta.trim()).monospace().small().color(MUTED));
            });
        }
    }

    fn sidebar_automation_presets(&mut self, ui: &mut egui::Ui) {
        ui.strong("Acceptor presets");
        let Some(saved) = self.selected().cloned() else {
            ui.label(
                RichText::new("Select an acceptor session.")
                    .color(MUTED)
                    .small(),
            );
            return;
        };
        if saved.profile.role != Role::Acceptor {
            ui.label(
                RichText::new("Switch to an Acceptor profile to apply presets.")
                    .color(MUTED)
                    .small(),
            );
            return;
        }
        let running = self.sessions.is_running(saved.id);
        let mut presets = builtin_automation_presets();
        presets.extend(self.automation_presets.iter().cloned());
        for preset in presets {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!running, egui::Button::new(&preset.name).small())
                    .on_disabled_hover_text("Stop the listener to apply a preset.")
                    .clicked()
                {
                    self.apply_automation_preset(saved.id, &preset.settings);
                }
                if let Some(id) = preset.id
                    && ui
                        .small_button("×")
                        .on_hover_text("Delete preset")
                        .clicked()
                {
                    self.delete_automation_preset(id);
                }
            });
        }
    }

    fn sidebar_saved_layouts(&mut self, ui: &mut egui::Ui) {
        ui.strong("Saved layouts");
        if self.saved_layouts.is_empty() {
            ui.label(
                RichText::new("Use 'Save layout' in the top bar to save custom arrangements.")
                    .color(MUTED)
                    .small(),
            );
            return;
        }
        let layouts = self.saved_layouts.clone();
        for item in layouts {
            ui.horizontal(|ui| {
                if ui.small_button(&item.name).clicked() {
                    self.apply_layout(item.clone());
                }
                if let Some(id) = item.id
                    && ui
                        .small_button("×")
                        .on_hover_text("Delete layout")
                        .clicked()
                {
                    self.delete_saved_layout(id);
                }
            });
        }
    }
}

fn session_card(
    ui: &mut egui::Ui,
    saved: &fixtester_desktop::store::SavedProfile,
    phase: Phase,
    selected: bool,
    unconfirmed: bool,
    auto_on: bool,
    errors: usize,
) -> bool {
    let dot_color = if unconfirmed {
        ERROR_RED
    } else if phase == Phase::Link(State::Active) {
        BUY_GREEN
    } else if phase == Phase::Listening {
        ACCENT
    } else if phase != Phase::Stopped {
        WARN_AMBER
    } else {
        MUTED
    };
    let role = if saved.profile.role == Role::Acceptor {
        "Listen"
    } else {
        "Connect"
    };
    let mut badges = String::new();
    if auto_on {
        badges.push_str("  [AUTO]");
    }
    if unconfirmed {
        badges.push_str("  [RST?]");
    }
    if errors > 0 {
        let _ = write!(badges, "  [{errors}!]");
    }
    let label = format!(
        "● {}{badges}\n{} · {role} · {}",
        saved.profile.name,
        saved.profile.version.begin_string(),
        phase.label()
    );
    let text_color = if selected {
        Color32::WHITE
    } else if phase == Phase::Link(State::Active) {
        ACCENT
    } else {
        dot_color
    };
    let button = egui::Button::selectable(selected, RichText::new(label).color(text_color))
        .min_size(egui::vec2(ui.available_width(), 46.0));
    ui.add(button).clicked()
}
