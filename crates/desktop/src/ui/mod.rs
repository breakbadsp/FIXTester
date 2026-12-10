mod blotter;
mod dialogs;
mod inspector;
mod sidebar;
mod timeline;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::Receiver,
};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, Modifiers, RichText, TextStyle};
use fix_dict::Version;
use fix_session::{Role, State};
use fixtester_desktop::Result;
use fixtester_desktop::model::inspect::{BlotterOrder, build_blotter};
use fixtester_desktop::model::templates::{
    AutomationPreset, InspectorDock, OrderTemplate, WorkspaceLayout, builtin_layouts,
};
use fixtester_desktop::model::{OrderKind, execution::automation::Settings};
use fixtester_desktop::store::{Entry, Filter, Reset, SavedProfile, Store};
use fixtester_desktop::transport::{Phase, Sessions, Status, UNCONFIRMED_RESET};

use dialogs::{Dialog, ProfileDraft};
use inspector::InspectorState;

const ACCENT: Color32 = Color32::from_rgb(99, 222, 193);
const BUY_GREEN: Color32 = Color32::from_rgb(74, 222, 128);
const SELL_RED: Color32 = Color32::from_rgb(248, 113, 113);
const ERROR_RED: Color32 = Color32::from_rgb(248, 113, 113);
const WARN_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const MUTED: Color32 = Color32::from_rgb(156, 173, 195);
const SURFACE: Color32 = Color32::from_rgb(21, 30, 44);
const BACKGROUND: Color32 = Color32::from_rgb(13, 21, 34);

pub fn style(ctx: &egui::Context) {
    let mut theme = egui::Style {
        visuals: egui::Visuals::dark(),
        ..Default::default()
    };
    theme.visuals.panel_fill = BACKGROUND;
    theme.visuals.window_fill = SURFACE;
    theme.visuals.extreme_bg_color = Color32::from_rgb(10, 17, 28);
    theme.visuals.faint_bg_color = SURFACE;
    theme.visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 44, 63);
    theme.visuals.widgets.hovered.bg_fill = Color32::from_rgb(43, 64, 82);
    theme.visuals.selection.bg_fill = Color32::from_rgb(26, 73, 74);
    theme.visuals.selection.stroke.color = ACCENT;
    theme.spacing.item_spacing = egui::vec2(8.0, 6.0);
    theme.spacing.interact_size.y = 26.0;
    theme
        .text_styles
        .get_mut(&TextStyle::Body)
        .iter_mut()
        .for_each(|font| font.size = 13.5);
    ctx.set_style_of(egui::Theme::Dark, theme);
    ctx.set_theme(egui::Theme::Dark);
}

pub struct Workspace {
    store: Store,
    sessions: Sessions,
    automation: BTreeMap<i64, Settings>,
    profiles: Vec<SavedProfile>,
    selected: Option<i64>,
    entries: Vec<Entry>,
    blotter: Vec<BlotterOrder>,
    error_counts: BTreeMap<i64, usize>,
    selected_row: Option<i64>,
    chain_filter: Option<Vec<i64>>,
    pages: Vec<Option<i64>>,
    filter: Filter,
    layout: WorkspaceLayout,
    saved_layouts: Vec<WorkspaceLayout>,
    order_templates: Vec<OrderTemplate>,
    automation_presets: Vec<AutomationPreset>,
    inspector: InspectorState,
    last_revision: Option<u64>,
    refresh: bool,
    search_changed: Option<Instant>,
    search_focus: bool,
    dialog: Option<Dialog>,
    notice: String,
    next_purge: Instant,
    smoke: Option<Arc<AtomicBool>>,
    exporting: Option<Receiver<Result<usize>>>,
    close_started: Option<Instant>,
}

impl Workspace {
    pub fn open(path: &Path, smoke: Option<Arc<AtomicBool>>) -> Result<Self> {
        let store = Store::open(path)?;
        let purged = store.purge()?;
        let profiles = store.profiles()?;
        let selected = profiles.first().map(|profile| profile.id);
        let mut automation = store.load_profile_automation().unwrap_or_default();
        // Safety invariant: saved automation rules persist across restarts,
        // but sessions always launch disarmed until explicitly enabled.
        for settings in automation.values_mut() {
            settings.enabled = false;
        }
        let layout = store.load_active_layout().unwrap_or_default();
        let saved_layouts = store.workspace_layouts().unwrap_or_default();
        let order_templates = store.order_templates().unwrap_or_default();
        let automation_presets = store.automation_presets().unwrap_or_default();
        let error_counts = store.session_error_counts().unwrap_or_default();
        let filter = Filter {
            hide_heartbeats: layout.hide_heartbeats,
            ..Filter::default()
        };
        Ok(Self {
            store,
            sessions: Sessions::default(),
            automation,
            profiles,
            selected,
            entries: Vec::new(),
            blotter: Vec::new(),
            error_counts,
            selected_row: None,
            chain_filter: None,
            pages: Vec::new(),
            filter,
            layout,
            saved_layouts,
            order_templates,
            automation_presets,
            inspector: InspectorState::initial(),
            last_revision: None,
            refresh: true,
            search_changed: None,
            search_focus: false,
            dialog: None,
            notice: String::new(),
            next_purge: Instant::now() + purge_interval(purged),
            smoke,
            exporting: None,
            close_started: None,
        })
    }

    fn select(&mut self, id: i64) {
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.notice.clear();
            self.chain_filter = None;
            self.reset_page();
        }
    }

    fn reset_page(&mut self) {
        self.pages.clear();
        self.selected_row = None;
        self.last_revision = None;
        self.refresh = true;
    }

    fn selected(&self) -> Option<&SavedProfile> {
        self.profiles
            .iter()
            .find(|saved| Some(saved.id) == self.selected)
    }

    fn status(&self) -> Option<Status> {
        let id = self.selected?;
        self.sessions.status(id).or_else(|| {
            let checkpoint = self.store.checkpoint(id).ok()?;
            Some(Status {
                phase: Phase::Stopped,
                seq: checkpoint.seq,
                notice: match checkpoint.reset {
                    Reset::None => String::new(),
                    Reset::Armed => "Sequence reset armed.".into(),
                    Reset::Unconfirmed => UNCONFIRMED_RESET.into(),
                },
                ..Status::default()
            })
        })
    }

    fn active(&self) -> bool {
        self.selected
            .and_then(|id| self.sessions.status(id))
            .is_some_and(|status| status.phase == Phase::Link(State::Active))
    }

    fn show_result(&mut self, result: Result<()>) {
        self.notice = result
            .err()
            .map_or_else(String::new, |error| error.to_string());
    }

    fn start_stop(&mut self) {
        let Some(saved) = self.selected().cloned() else {
            return;
        };
        if self.sessions.is_running(saved.id) {
            self.sessions.stop(saved.id);
            self.disarm_automation(saved.id);
            self.notice = "Stopping session…".into();
        } else {
            let settings = self.automation.get(&saved.id).cloned().unwrap_or_default();
            let result = self
                .sessions
                .start_with_automation(&self.store, saved, &settings);
            self.show_result(result);
            self.refresh = true;
        }
    }

    fn automation_button(&mut self, ui: &mut egui::Ui, id: i64) {
        let enabled = self
            .automation
            .get(&id)
            .is_some_and(|settings| settings.enabled);
        let label = if enabled {
            "Automation on"
        } else {
            "Automation off"
        };
        if ui.button(label).clicked() {
            self.dialog = Some(Dialog::Automation(id));
        }
    }

    fn disarm_automation(&mut self, id: i64) {
        if let Some(settings) = self.automation.get_mut(&id) {
            settings.enabled = false;
            let _ = self.store.save_profile_automation(id, settings);
        }
    }

    pub(super) fn persist_automation(&self, id: i64) {
        if let Some(settings) = self.automation.get(&id) {
            let _ = self.store.save_profile_automation(id, settings);
        }
    }

    pub(super) fn apply_automation_preset(&mut self, id: i64, settings: &Settings) {
        self.automation.insert(id, settings.clone());
        let _ = self.store.save_profile_automation(id, settings);
        self.notice = "Applied acceptor automation preset.".into();
    }

    pub(super) fn persist_active_layout(&self) {
        let _ = self.store.save_active_layout(&self.layout);
    }

    pub(super) fn apply_layout(&mut self, layout: WorkspaceLayout) {
        self.filter.hide_heartbeats = layout.hide_heartbeats;
        self.layout = layout;
        self.persist_active_layout();
        self.reset_page();
    }

    pub(super) fn reload_templates(&mut self) {
        if let Ok(items) = self.store.order_templates() {
            self.order_templates = items;
        }
        if let Ok(presets) = self.store.automation_presets() {
            self.automation_presets = presets;
        }
        if let Ok(layouts) = self.store.workspace_layouts() {
            self.saved_layouts = layouts;
        }
    }

    pub(super) fn delete_order_template(&mut self, id: i64) {
        if let Err(error) = self.store.delete_order_template(id) {
            self.notice = error.to_string();
        } else {
            self.reload_templates();
        }
    }

    pub(super) fn delete_automation_preset(&mut self, id: i64) {
        if let Err(error) = self.store.delete_automation_preset(id) {
            self.notice = error.to_string();
        } else {
            self.reload_templates();
        }
    }

    pub(super) fn delete_saved_layout(&mut self, id: i64) {
        if let Err(error) = self.store.delete_workspace_layout(id) {
            self.notice = error.to_string();
        } else {
            self.reload_templates();
        }
    }

    fn poll(&mut self) {
        if Instant::now() >= self.next_purge {
            let done = match self.store.purge() {
                Ok(done) => {
                    self.refresh = true;
                    done
                }
                Err(error) => {
                    self.notice = error.to_string();
                    true
                }
            };
            self.next_purge = Instant::now() + purge_interval(done);
        }
        self.poll_export();

        let Some(id) = self.selected else { return };
        if let Some(changed) = self.search_changed {
            if changed.elapsed() < Duration::from_millis(180) {
                return;
            }
            self.search_changed = None;
        }
        let revision = self.sessions.status(id).map(|status| status.revision);
        if self.refresh || (self.pages.is_empty() && revision != self.last_revision) {
            self.last_revision = revision;
            self.refresh = false;
            match self
                .store
                .history(id, &self.filter, self.pages.last().copied().flatten())
            {
                Ok(rows) => {
                    let version = self
                        .selected()
                        .map_or(Version::Fix44, |s| s.profile.version);
                    self.blotter = build_blotter(version, &rows);
                    self.entries = rows;
                }
                Err(error) => self.notice = error.to_string(),
            }
            if let Ok(counts) = self.store.session_error_counts() {
                self.error_counts = counts;
            }
        }
    }

    fn poll_export(&mut self) {
        if let Some(rx) = &self.exporting {
            match rx.try_recv() {
                Ok(result) => {
                    self.notice = result.map_or_else(
                        |error| error.to_string(),
                        |count| format!("Exported {count} records."),
                    );
                    self.exporting = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.notice = "Export stopped.".into();
                    self.exporting = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn session_bar(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        let status = self.status().unwrap_or_default();
        let running = self.sessions.is_running(saved.id);
        ui.horizontal_wrapped(|ui| {
            ui.heading(&saved.profile.name);
            let color = match status.phase {
                Phase::Link(State::Active) => BUY_GREEN,
                Phase::Listening => ACCENT,
                Phase::Stopped => MUTED,
                _ => WARN_AMBER,
            };
            ui.label(
                RichText::new(format!("● {}", status.phase.label()))
                    .color(color)
                    .strong(),
            );
            ui.separator();
            ui.monospace(format!(
                "Next TX {:>3}   Next RX {:>3}",
                status.seq.next_sender, status.seq.next_target
            ));
            ui.separator();
            self.layout_picker(ui);
        });
        self.session_controls(ui, saved, running);
        let notice = if self.notice.is_empty() {
            &status.notice
        } else {
            &self.notice
        };
        if !notice.is_empty() {
            let color = notice_color(notice);
            ui.label(RichText::new(notice).color(color));
        }
        ui.separator();
        self.actions(ui);
    }

    fn session_controls(&mut self, ui: &mut egui::Ui, saved: &SavedProfile, running: bool) {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "{}  ·  {} → {}  ·  {}",
                    saved.profile.version.begin_string(),
                    saved.profile.sender,
                    saved.profile.target,
                    saved.profile.address
                ))
                .color(MUTED),
            );
            if ui
                .button(if running {
                    "Stop"
                } else if saved.profile.role == Role::Acceptor {
                    "Listen"
                } else {
                    "Connect"
                })
                .on_hover_text("F5")
                .clicked()
            {
                self.start_stop();
            }
            if saved.profile.role == Role::Acceptor {
                self.automation_button(ui, saved.id);
            }
            if ui
                .add_enabled(!running, egui::Button::new("Edit profile"))
                .clicked()
            {
                self.dialog = Some(Dialog::Profile(ProfileDraft::from(saved)));
            }
            if ui
                .add_enabled(!running, egui::Button::new("Reset sequences…"))
                .clicked()
            {
                self.dialog = Some(Dialog::Reset(saved.id));
            }
        });
    }

    fn layout_picker(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Layout:").small().color(MUTED));
        let mut chosen = None;
        egui::ComboBox::from_id_salt("workspace-layout")
            .selected_text(&self.layout.name)
            .width(155.0)
            .show_ui(ui, |ui| {
                for item in builtin_layouts() {
                    if ui
                        .selectable_label(self.layout.name == item.name, &item.name)
                        .clicked()
                    {
                        chosen = Some(item);
                    }
                }
                if !self.saved_layouts.is_empty() {
                    ui.separator();
                    for item in &self.saved_layouts {
                        if ui
                            .selectable_label(self.layout.name == item.name, &item.name)
                            .clicked()
                        {
                            chosen = Some(item.clone());
                        }
                    }
                }
            });
        if let Some(layout) = chosen {
            self.apply_layout(layout);
        }
        if ui.small_button("Save layout").clicked() {
            self.dialog = Some(Dialog::SaveLayout(self.layout.name.clone()));
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        let active = self.active();
        ui.horizontal_wrapped(|ui| {
            for (kind, name, key) in [
                (OrderKind::New, "New limit", "Ctrl+N"),
                (OrderKind::Replace, "Replace", "Ctrl+R"),
                (OrderKind::Cancel, "Cancel order", "Ctrl+K"),
            ] {
                let label = if kind == OrderKind::New {
                    RichText::new(name).strong().color(ACCENT)
                } else {
                    RichText::new(name)
                };
                if ui
                    .add_enabled(active, egui::Button::new(label))
                    .on_hover_text(key)
                    .clicked()
                {
                    self.open_order(kind, true);
                }
            }
            let multileg = self
                .selected()
                .is_some_and(|saved| saved.profile.version != Version::Fix42);
            if ui
                .add_enabled(active && multileg, egui::Button::new("Multileg order"))
                .on_disabled_hover_text("Multileg orders require FIX 4.3 or 4.4.")
                .clicked()
            {
                self.open_grouped(true);
            }
            if ui
                .add_enabled(active, egui::Button::new("Order list"))
                .clicked()
            {
                self.open_grouped(false);
            }
            if ui
                .add_enabled(active, egui::Button::new("Tag editor"))
                .on_hover_text("Ctrl+T")
                .clicked()
            {
                self.open_tags();
            }
        });
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() {
            return;
        }
        let command = |key| ctx.input_mut(|input| input.consume_key(Modifiers::CTRL, key));
        if command(Key::F) {
            self.search_focus = true;
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F5)) {
            self.start_stop();
        }
        if self.active() {
            for (key, kind) in [
                (Key::N, OrderKind::New),
                (Key::R, OrderKind::Replace),
                (Key::K, OrderKind::Cancel),
            ] {
                if command(key) {
                    self.open_order(kind, true);
                    return;
                }
            }
            if command(Key::T) {
                self.open_tags();
            }
        }
    }

    fn smoke_frame(&mut self, ctx: &egui::Context) {
        if let Some(report) = self.smoke.take() {
            let ctx = ctx.clone();
            ctx.clone().request_screenshot(move |image| {
                let has_content = image.pixels.first().is_some_and(|first| {
                    image
                        .pixels
                        .iter()
                        .filter(|pixel| *pixel != first)
                        .take(1024)
                        .count()
                        == 1024
                });
                report.store(has_content, Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            });
        }
    }

    fn close(&mut self, ctx: &egui::Context) {
        if self.sessions.count() == 0 {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) && self.close_started.is_none() {
            self.close_started = Some(Instant::now());
            for profile in &self.profiles {
                self.sessions.stop(profile.id);
            }
        }
        if self
            .close_started
            .is_some_and(|start| start.elapsed() < Duration::from_secs(4))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let was_closing = self.close_started.is_some();
        self.close(&ctx);
        if was_closing
            && (self.sessions.count() == 0
                || self
                    .close_started
                    .is_some_and(|time| time.elapsed() >= Duration::from_secs(4)))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.poll();
        self.keyboard(&ctx);

        // Column 1: Docked Sessions & Templates rail
        let left_resp = egui::Panel::left("sessions")
            .resizable(true)
            .default_size(self.layout.left_width)
            .size_range(165.0..=320.0)
            .show(ui, |ui| self.sidebar(ui));
        self.layout.left_width = left_resp.response.rect.width();

        let selected = self.selected().cloned();

        // Column 3: Always-docked Inspector (Right or Bottom)
        if let Some(saved) = selected.as_ref() {
            match self.layout.inspector_dock {
                InspectorDock::Right => {
                    let right_resp = egui::Panel::right("inspector")
                        .resizable(true)
                        .default_size(self.layout.right_width)
                        .size_range(240.0..=540.0)
                        .show(ui, |ui| self.docked_inspector(ui, saved.profile.version));
                    self.layout.right_width = right_resp.response.rect.width();
                }
                InspectorDock::Bottom => {
                    let bot_resp = egui::Panel::bottom("inspector")
                        .resizable(true)
                        .default_size(self.layout.bottom_height)
                        .size_range(130.0..=440.0)
                        .show(ui, |ui| self.docked_inspector(ui, saved.profile.version));
                    self.layout.bottom_height = bot_resp.response.rect.height();
                }
            }
        }

        // Column 2: Active session workspace (single session focus)
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(saved) = selected {
                self.session_bar(ui, &saved);
                self.timeline(ui, &saved);
            } else {
                ui.add_space(32.0);
                ui.heading("Set up a FIX session");
                ui.label("Add a profile with the FIX version, CompIDs, and TCP address.");
                if ui.button("Add profile").clicked() {
                    self.dialog = Some(Dialog::Profile(ProfileDraft::default()));
                }
            }
        });

        self.draw_dock_overlay(&ctx);
        self.show_dialog(&ctx);
        self.smoke_frame(&ctx);
        ctx.request_repaint_after(Duration::from_millis(125));
    }

    fn draw_dock_overlay(&self, ctx: &egui::Context) {
        if !self.inspector.dragging {
            return;
        }
        let rect = ctx.content_rect();
        let cursor = ctx.pointer_latest_pos().unwrap_or(rect.center());
        let is_bottom = cursor.y > rect.bottom() - rect.height() * 0.34;
        let zone = if is_bottom {
            egui::Rect::from_min_max(
                egui::pos2(rect.left() + 180.0, rect.bottom() - rect.height() * 0.32),
                rect.max,
            )
        } else {
            egui::Rect::from_min_max(
                egui::pos2(rect.right() - 320.0, rect.top() + 10.0),
                rect.max,
            )
        };
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("dock-overlay"),
        ));
        painter.rect(
            zone,
            6.0,
            Color32::from_rgba_unmultiplied(99, 222, 193, 38),
            egui::Stroke::new(2.0, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
}

fn notice_color(notice: &str) -> Color32 {
    let lower = notice.to_ascii_lowercase();
    if lower.contains("not confirmed")
        || lower.contains("failed")
        || lower.contains("error")
        || lower.contains("cannot")
        || lower.contains("reject")
    {
        ERROR_RED
    } else if lower.contains("stopping") || lower.contains("armed") || lower.contains("skipped") {
        WARN_AMBER
    } else {
        MUTED
    }
}

impl eframe::App for Workspace {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

#[cfg(test)]
mod verification;

fn purge_interval(done: bool) -> Duration {
    if done {
        Duration::from_secs(30)
    } else {
        Duration::from_millis(125)
    }
}
