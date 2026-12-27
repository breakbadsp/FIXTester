use std::fmt::Write as _;

use egui::{self, Color32, RichText, Stroke};
use fix_session::Role;
use fixtester_desktop::design::{control, dock, font, radius, space, stroke};
use fixtester_desktop::model::SESSIONS_MAX;
use fixtester_desktop::model::dock::DockPanel;
use fixtester_desktop::model::templates::{LeftTab, builtin_automation_presets};
use fixtester_desktop::status::{self, SessionState, is_sell_side};
use fixtester_desktop::store::Reset;
use fixtester_desktop::transport::Phase;

use super::dialogs::{Dialog, ProfileDraft};
use super::kit::{self, ButtonKind, Tone};
use super::theme::{self, Palette};
use super::{Workspace, WorkspaceView, paint_left_accent};

/// The top bar shows the commit of the build from this width up, where even a `-dirty` commit
/// leaves room for the full layout name. Help always shows it.
const WIDE_BAR: f32 = 1220.0;

impl Workspace {
    /// The Sessions panel. `docked` is false where it cannot move: outside Workstation.
    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui, docked: bool) {
        let p = self.palette();
        let load_running = self.load_panel.coordinator.is_running();
        if load_running
            && ui
                .add(kit::button(
                    &p,
                    ButtonKind::Destructive,
                    RichText::new("Abort load test").strong(),
                ))
                .on_hover_text("Stop the load test without waiting for replies.")
                .clicked()
        {
            self.load_panel.coordinator.stop(true);
            self.load_panel.notice = "Aborting load test…".into();
            self.load_panel.notice_error = false;
        }
        let prev_tab = self.layout.left_tab;
        ui.horizontal(|ui| {
            if docked {
                self.grip(ui, DockPanel::Sessions, None);
            }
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

    pub(super) fn workspace_tabs(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        let active_count = self.sessions.count();
        let version = if ui.available_width() < WIDE_BAR {
            fixtester_desktop::RELEASE
        } else {
            fixtester_desktop::VERSION
        };
        ui.horizontal(|ui| {
            theme::brand_mark(ui, font::DISPLAY);
            theme::status_beacon(ui, p.accent, active_count > 0, radius::MD);
            ui.heading(
                RichText::new(version)
                    .size(font::TITLE)
                    .strong()
                    .color(p.text),
            )
            .on_hover_text(fixtester_desktop::VERSION);
            ui.separator();
            ui.selectable_value(&mut self.view, WorkspaceView::Workstation, "Workstation");
            let load = if self.load_panel.coordinator.is_running() {
                "Load & Benchmark · RUN"
            } else {
                "Load & Benchmark"
            };
            if ui
                .selectable_value(&mut self.view, WorkspaceView::Load, load)
                .changed()
            {
                self.load_panel.refresh_lists(&self.store);
            }
            ui.selectable_value(&mut self.view, WorkspaceView::Tests, "FIX Conformance")
                .on_hover_text("Analyze FIX messages and test counterparty behaviour");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tone = if active_count > 0 {
                    Tone::Positive
                } else {
                    Tone::Neutral
                };
                kit::badge(ui, &p, tone, &format!("{active_count}/{SESSIONS_MAX}"))
                    .on_hover_text("Running sessions");
                if ui.button("Help").on_hover_text("F1").clicked() {
                    self.help_open = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    // Pushes the pickers to the right edge, in reading order, and uses a compact
                    // Layout label when narrow so the pickers never overlap the session badge.
                    let compact = ui.available_width() < dock::CENTER;
                    let id = egui::Id::unique(("top-bar-pickers", compact));
                    let used: f32 = ui.data(|data| data.get_temp(id)).unwrap_or_default();
                    if used > 0.0 {
                        ui.add_space((ui.available_width() - used - space::MD).max(0.0));
                    }
                    let pickers = ui.scope(|ui| {
                        self.theme_picker(ui);
                        ui.separator();
                        self.layout_menu(ui, compact);
                    });
                    let width = pickers.response.rect.width();
                    ui.data_mut(|data| data.insert_temp(id, width));
                });
            });
        });
    }

    fn sidebar_sessions(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        if ui
            .add_sized(
                [ui.available_width(), control::HEIGHT],
                kit::button(
                    &p,
                    ButtonKind::Primary,
                    RichText::new("+  Add profile").strong(),
                ),
            )
            .clicked()
        {
            self.open_dialog(Dialog::Profile(ProfileDraft::default()));
        }
        if let Some(saved) = self.selected() {
            let id = saved.id;
            let idle = !self.sessions.is_running(id)
                && !self.load_panel.coordinator.uses_profile(id)
                && !self.pending_ops.contains_key(&id);
            let name = saved.profile.name.clone();
            ui.add_enabled_ui(idle, |ui| {
                ui.menu_button("Delete session…", |ui| {
                    ui.label(format!("Delete {name}, its history, and sequence numbers?"));
                    if ui.button("Delete permanently").clicked() {
                        self.delete_session(id);
                        ui.close();
                    }
                });
            });
        }
        ui.add_space(space::SM);
        egui::ScrollArea::vertical()
            .id_salt("profiles")
            .show(ui, |ui| {
                let mut next = None;
                for saved in &self.profiles {
                    let phase = self
                        .sessions
                        .status(saved.id)
                        .map_or(Phase::Stopped, |status| status.phase);
                    let session = SessionState::of(phase, self.sessions.is_stopping(saved.id));
                    let reset = self
                        .store
                        .checkpoint(saved.id)
                        .map_or(Reset::None, |cp| cp.reset);
                    let auto_on = saved.profile.role == Role::Acceptor
                        && self.automation.get(&saved.id).is_some_and(|s| s.enabled);
                    let sync_on = self.is_auto_match(saved.id);
                    let errors = self.error_counts.get(&saved.id).copied().unwrap_or(0);
                    let card = SessionCardState {
                        session,
                        reset,
                        selected: self.selected == Some(saved.id),
                        auto_on,
                        sync_on,
                        errors,
                    };
                    if session_card(ui, saved, card, &p) {
                        next = Some(saved.id);
                    }
                    ui.add_space(space::SM);
                }
                if let Some(id) = next {
                    self.select(id);
                }
            });
    }

    fn delete_session(&mut self, id: i64) {
        if let Err(err) = self.sessions.delete_profile(&self.store, id) {
            self.notice = err.to_string();
            return;
        }
        self.profiles.retain(|saved| saved.id != id);
        self.automation.remove(&id);
        self.auto_match.remove(&id);
        self.execution_defaults.remove(&id);
        self.error_counts.remove(&id);
        self.selected = self.profiles.first().map(|saved| saved.id);
        self.entries.clear();
        self.message_details.clear();
        self.order_rows.clear();
        self.blotter.clear();
        self.show_order_chain(None);
        self.reset_page();
        self.notice = "Session deleted.".into();
    }

    fn sidebar_templates(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("templates-sidebar")
            .show(ui, |ui| {
                self.sidebar_order_templates(ui);
                ui.add_space(space::MD);
                ui.separator();
                self.sidebar_automation_presets(ui);
                ui.add_space(space::MD);
                ui.separator();
                self.sidebar_saved_layouts(ui);
            });
    }

    fn sidebar_order_templates(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Order templates")
                    .strong()
                    .color(p.accent_bright),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Import").clicked() {
                    self.open_dialog(Dialog::ImportTemplates(String::new()));
                }
                if ui.small_button("Export").clicked() {
                    self.open_dialog(Dialog::ExportTemplates(String::new()));
                }
            });
        });
        if self.order_templates.is_empty() {
            ui.label(
                RichText::new("No saved templates yet. Save one from New Order.")
                    .color(p.muted)
                    .small(),
            );
            return;
        }
        let active = self.active();
        let templates = self.order_templates.clone();
        for tpl in &templates {
            let is_sell = is_sell_side(&tpl.values.side);
            let side_color = if is_sell { p.sell_bright } else { p.buy };
            let frame = theme::card_frame(&p).show(ui, |ui| {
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
                let (side, _) = status::side(&tpl.values.side);
                let meta = format!(
                    "{side} {} {} {}",
                    tpl.values.quantity, tpl.values.symbol, tpl.values.price
                );
                ui.label(
                    RichText::new(meta.trim())
                        .monospace()
                        .small()
                        .color(side_color),
                );
            });
            let card = frame.response.rect;
            paint_left_accent(ui, card, radius::LG, side_color, stroke::THICK);
            ui.add_space(space::SM);
        }
    }

    fn sidebar_automation_presets(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.label(
            RichText::new("Acceptor presets")
                .strong()
                .color(p.accent_bright),
        );
        let Some(saved) = self.selected().cloned() else {
            ui.label(
                RichText::new("Select an acceptor session.")
                    .color(p.muted)
                    .small(),
            );
            return;
        };
        if saved.profile.role != Role::Acceptor {
            ui.label(
                RichText::new("Switch to an Acceptor profile to apply presets.")
                    .color(p.muted)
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
        let p = self.palette();
        ui.label(
            RichText::new("Saved layouts")
                .strong()
                .color(p.accent_bright),
        );
        if self.saved_layouts.is_empty() {
            ui.label(
                RichText::new(
                    "Use Layout > Save layout in the top bar to save custom arrangements.",
                )
                .color(p.muted)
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

#[derive(Clone, Copy)]
struct SessionCardState {
    session: SessionState,
    reset: Reset,
    selected: bool,
    auto_on: bool,
    sync_on: bool,
    errors: usize,
}

fn session_card(
    ui: &mut egui::Ui,
    saved: &fixtester_desktop::store::SavedProfile,
    state: SessionCardState,
    p: &Palette,
) -> bool {
    let SessionCardState {
        session,
        reset,
        selected,
        auto_on,
        sync_on,
        errors,
    } = state;
    let unconfirmed = reset == Reset::Unconfirmed;
    let (phase_label, phase_tone) = session.status();
    let pulsing = session != SessionState::Stopped;
    let phase_color = kit::colors(phase_tone, p).0;
    let accent = if unconfirmed {
        p.sell_bright
    } else {
        phase_color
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
    if sync_on {
        badges.push_str("  [SYNC]");
    }
    if unconfirmed {
        badges.push_str("  [RST?]");
    }
    if errors > 0 {
        let _ = write!(badges, "  [{errors}!]");
    }
    let label = format!(
        "   {}{badges}\n   {} · {role} · {}",
        saved.profile.name,
        saved.profile.version.begin_string(),
        phase_label
    );
    let text_color = if selected || pulsing { p.text } else { p.muted };
    let anim_id = egui::Id::unique(("session-card-hover", saved.id));
    let hovered_t = ui.ctx().animate_bool(anim_id, selected);
    let base_fill = if selected {
        theme::lerp_color(p.surface_elevated, accent, 0.14)
    } else {
        p.surface_recessed
    };
    let border_color = theme::lerp_color(p.border, accent, 0.25 + hovered_t * 0.65);
    let button = egui::Button::selectable(selected, RichText::new(label).color(text_color))
        .fill(base_fill)
        .stroke(Stroke::new(stroke::THIN, border_color))
        .corner_radius(radius::LG)
        .min_size(egui::vec2(ui.available_width(), 2.0 * control::HEIGHT));
    let response = ui.add(button);
    paint_left_accent(
        ui,
        response.rect,
        radius::LG,
        accent,
        if selected {
            stroke::THICK + stroke::THIN
        } else {
            stroke::THICK
        },
    );
    paint_card_dot(ui, response.rect, accent, pulsing);
    response.clicked()
}

fn paint_card_dot(ui: &egui::Ui, rect: egui::Rect, color: Color32, pulsing: bool) {
    let dot_center = egui::pos2(rect.left() + 12.0, rect.top() + 15.0);
    if pulsing {
        let time = ui.ctx().input(|i| i.time);
        #[allow(clippy::cast_possible_truncation)]
        let wave = ((time * 1.45).rem_euclid(1.0)) as f32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let alpha = ((1.0 - wave) * 125.0).clamp(0.0, 255.0) as u8;
        let ring = theme::with_alpha(color, alpha);
        ui.painter().circle_stroke(
            dot_center,
            3.5 + wave * 4.5,
            Stroke::new(stroke::THIN, ring),
        );
    }
    ui.painter().circle_filled(dot_center, radius::SM, color);
}
