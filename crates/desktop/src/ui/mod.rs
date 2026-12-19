mod blotter;
mod dialogs;
mod inspector;
mod kit;
mod load;
mod session_controls;
mod sidebar;
mod tests;
mod theme;
mod timeline;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::Receiver,
};
use std::time::{Duration, Instant};

use egui::{self, Color32, Key, Modifiers, RichText, Stroke};
use fix_dict::Version;
use fix_session::State;
use fixtester_desktop::Result;
use fixtester_desktop::design::{dialog, field, panel, radius, space, stroke};
use fixtester_desktop::model::blotter::Selection;
use fixtester_desktop::model::bulk;
use fixtester_desktop::model::inspect::{BlotterOrder, build_blotter, chain_rows};
use fixtester_desktop::model::templates::{
    AutomationPreset, InspectorDock, OrderTemplate, ThemeId, WorkspaceLayout, builtin_layouts,
};
use fixtester_desktop::model::{
    OrderKind,
    execution::{ExecutionDefaults, automation::Settings},
    multileg::{MultilegAction, MultilegAssetClass},
};
use fixtester_desktop::store::{Entry, Filter, Reset, SavedProfile, Store};
use fixtester_desktop::transport::{Handle, Phase, Send, Sessions, Status, UNCONFIRMED_RESET};

use dialogs::{Dialog, ProfileDraft};
use inspector::InspectorState;
use kit::{ButtonKind, Tone};
use session_controls::{PendingSessionOp, SeqDraft};
use theme::Palette;

pub fn style(ctx: &egui::Context) {
    theme::apply_theme(ctx, ThemeId::default());
}

#[derive(Debug, Default)]
pub(super) struct MotionState {
    last_seq: Option<(i64, u64, u64)>,
    pub(super) tx_flash: Option<Instant>,
    pub(super) rx_flash: Option<Instant>,
    pub(super) entry_arrivals: BTreeMap<i64, Instant>,
    last_seen_entry: Option<(i64, i64)>,
    last_notice: String,
    pub(super) notice_at: Option<Instant>,
    pub(super) dialog_opened_at: Option<Instant>,
}

impl MotionState {
    fn is_active(&self) -> bool {
        theme::flash_factor(self.tx_flash, 600.0) > 0.0
            || theme::flash_factor(self.rx_flash, 600.0) > 0.0
            || theme::flash_factor(self.notice_at, 320.0) > 0.0
            || theme::flash_factor(self.dialog_opened_at, 260.0) > 0.0
            || self
                .entry_arrivals
                .values()
                .any(|at| theme::flash_factor(Some(*at), 750.0) > 0.0)
    }

    fn track_seq(&mut self, id: i64, next_sender: u64, next_target: u64) {
        if let Some((prev_id, prev_tx, prev_rx)) = self.last_seq
            && prev_id == id
        {
            let now = Instant::now();
            if next_sender != prev_tx {
                self.tx_flash = Some(now);
            }
            if next_target != prev_rx {
                self.rx_flash = Some(now);
            }
        }
        self.last_seq = Some((id, next_sender, next_target));
    }

    fn track_entries(&mut self, id: i64, entries: &[Entry]) {
        let newest = entries.first().map(|e| e.id);
        let now = Instant::now();
        if let (Some((prev_id, prev_newest)), Some(curr_newest)) = (self.last_seen_entry, newest)
            && prev_id == id
            && curr_newest > prev_newest
        {
            for entry in entries.iter().take(24) {
                if entry.id > prev_newest {
                    self.entry_arrivals.insert(entry.id, now);
                }
            }
        }
        self.entry_arrivals
            .retain(|_, at| at.elapsed() < Duration::from_millis(900));
        self.last_seen_entry = newest.map(|n| (id, n));
    }

    fn track_notice(&mut self, text: &str) {
        if text != self.last_notice {
            self.last_notice.clear();
            self.last_notice.push_str(text);
            if !text.is_empty() {
                self.notice_at = Some(Instant::now());
            }
        }
    }
}

#[derive(Debug)]
pub struct SmokeConfig {
    report: Arc<AtomicBool>,
    exercise_resize: bool,
    step: usize,
    frames_in_step: usize,
    awaiting_screenshot: bool,
}

impl SmokeConfig {
    pub fn frame(report: Arc<AtomicBool>) -> Self {
        Self {
            report,
            exercise_resize: false,
            step: 0,
            frames_in_step: 0,
            awaiting_screenshot: false,
        }
    }

    pub fn resize(report: Arc<AtomicBool>) -> Self {
        Self {
            report,
            exercise_resize: true,
            step: 0,
            frames_in_step: 0,
            awaiting_screenshot: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceView {
    Workstation,
    Load,
    Tests,
}

pub struct Workspace {
    store: Store,
    sessions: Sessions,
    automation: BTreeMap<i64, Settings>,
    auto_match: BTreeMap<i64, bool>,
    execution_defaults: BTreeMap<i64, ExecutionDefaults>,
    pending_ops: BTreeMap<i64, PendingSessionOp>,
    seq_draft: SeqDraft,
    profiles: Vec<SavedProfile>,
    selected: Option<i64>,
    entries: Vec<Entry>,
    /// The newest history page with no filter: the source of the blotter and the order book.
    order_rows: Vec<Entry>,
    blotter: Vec<BlotterOrder>,
    /// Current state of the orders this session sent, from the unfiltered history.
    order_book: Vec<BlotterOrder>,
    blotter_selection: Selection,
    /// Result of the last bulk action, shown in the blotter.
    bulk_notice: Option<String>,
    /// Sends one bulk message and waits for the session; tests replace it.
    bulk_send: fn(&Handle, Send) -> Result<()>,
    bulk_run: Option<blotter::BulkRun>,
    bulk_gate: bulk::BulkGate,
    error_counts: BTreeMap<i64, usize>,
    selected_row: Option<i64>,
    /// Root ClOrdID of the order whose messages the timeline shows; the filter holds its rows.
    order_chain: Option<String>,
    /// After a New order is sent: the newest history row before it. The first order of the
    /// selected session with a newer first message becomes the order chain.
    follow_after: Option<i64>,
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
    applied_theme: Option<ThemeId>,
    motion: MotionState,
    next_purge: Instant,
    smoke: Option<SmokeConfig>,
    exporting: Option<Receiver<Result<usize>>>,
    close_started: Option<Instant>,
    view: WorkspaceView,
    tests: tests::Panel,
    load_panel: load::LoadPanelState,
}

impl Workspace {
    pub fn open(path: &Path, smoke: Option<SmokeConfig>) -> Result<Self> {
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
        let auto_match = store.load_profile_auto_match().unwrap_or_default();
        let execution_defaults = store.load_all_execution_defaults().unwrap_or_default();
        let layout = store.load_active_layout().unwrap_or_default();
        let saved_layouts = store.workspace_layouts().unwrap_or_default();
        let order_templates = store.order_templates().unwrap_or_default();
        let automation_presets = store.automation_presets().unwrap_or_default();
        let error_counts = store.session_error_counts().unwrap_or_default();
        let filter = Filter {
            categories: layout.categories,
            ..Filter::default()
        };
        Ok(Self {
            store,
            sessions: Sessions::default(),
            automation,
            auto_match,
            execution_defaults,
            pending_ops: BTreeMap::new(),
            seq_draft: SeqDraft::default(),
            profiles,
            selected,
            entries: Vec::new(),
            order_rows: Vec::new(),
            blotter: Vec::new(),
            order_book: Vec::new(),
            blotter_selection: Selection::default(),
            bulk_notice: None,
            bulk_send: bulk::send_and_wait,
            bulk_run: None,
            bulk_gate: bulk::BulkGate::default(),
            error_counts,
            selected_row: None,
            order_chain: None,
            follow_after: None,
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
            applied_theme: None,
            motion: MotionState::default(),
            next_purge: Instant::now() + purge_interval(purged),
            smoke,
            exporting: None,
            close_started: None,
            view: WorkspaceView::Workstation,
            tests: tests::Panel::default(),
            load_panel: load::LoadPanelState::default(),
        })
    }

    fn palette(&self) -> Palette {
        Palette::for_theme(self.layout.theme)
    }

    fn open_dialog(&mut self, dialog: Dialog) {
        self.motion.dialog_opened_at = Some(Instant::now());
        self.dialog = Some(dialog);
    }

    fn select(&mut self, id: i64) {
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.notice.clear();
            self.show_order_chain(None);
            self.blotter_selection = Selection::default();
            self.bulk_notice = None;
            self.reset_page();
        }
    }

    fn reset_page(&mut self) {
        self.pages.clear();
        self.selected_row = None;
        self.last_revision = None;
        self.refresh = true;
    }

    /// Limits the timeline to the messages of `order` and selects its first message; `None`
    /// shows every order again and keeps the selected message.
    fn show_order_chain(&mut self, order: Option<&BlotterOrder>) {
        let kept = self.selected_row;
        self.follow_after = None;
        self.reset_page();
        self.order_chain = order.map(|order| order.root_cl_ord_id.clone());
        self.filter.chain = order.map(|order| order.chain_entry_ids.clone());
        self.selected_row = order.map_or(kept, |order| order.chain_entry_ids.first().copied());
    }

    /// Shows the chain of the next order that session `id` sends, as a row click does.
    fn follow_new_order(&mut self, id: i64) {
        if self.selected == Some(id) {
            self.follow_after = Some(self.order_rows.first().map_or(0, |row| row.id));
        }
    }

    /// A message of the timeline page or of the newest unfiltered page.
    fn history_row(&self, id: i64) -> Option<&Entry> {
        self.entries
            .iter()
            .chain(&self.order_rows)
            .find(|row| row.id == id)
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
        if self.load_panel.coordinator.uses_profile(saved.id) {
            self.notice = "This profile is currently used by an active load test.".into();
            return;
        }
        self.show_order_chain(None);
        if self.sessions.is_running(saved.id) {
            self.pending_ops.remove(&saved.id);
            self.sessions.stop(saved.id);
            self.disarm_automation(saved.id);
            self.notice = "Stopping session…".into();
        } else {
            self.start_session_with_options(saved.id, false);
        }
    }

    fn automation_button(&mut self, ui: &mut egui::Ui, id: i64) {
        let p = self.palette();
        let enabled = self
            .automation
            .get(&id)
            .is_some_and(|settings| settings.enabled);
        let button = if enabled {
            kit::button(
                &p,
                ButtonKind::Primary,
                RichText::new("Automation on").strong(),
            )
        } else {
            egui::Button::new("Automation off")
        };
        if ui.add(button).clicked() {
            self.open_dialog(Dialog::Automation(id));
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

    pub(super) fn apply_layout(&mut self, mut layout: WorkspaceLayout) {
        // Keep the user's currently chosen color theme when switching builtin layouts.
        if layout.id.is_none() {
            layout.theme = self.layout.theme;
        }
        self.filter.categories = layout.categories;
        self.layout = layout;
        self.persist_active_layout();
        self.reset_page();
    }

    pub(super) fn set_theme(&mut self, theme: ThemeId) {
        if self.layout.theme != theme {
            self.layout.theme = theme;
            self.applied_theme = None;
            self.persist_active_layout();
        }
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
        self.poll_pending_ops();
        self.poll_bulk();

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
            if let Err(error) = self.load_history(id) {
                self.notice = error.to_string();
            }
            if let Ok(counts) = self.store.session_error_counts() {
                self.error_counts = counts;
            }
        }
    }

    /// Reads the orders from the newest unfiltered page, then the timeline page. The order
    /// chain resolves again each time, so new messages of the order show.
    fn load_history(&mut self, id: i64) -> Result<()> {
        let version = self
            .selected()
            .map_or(Version::Fix44, |saved| saved.profile.version);
        let newest = self.store.history(id, &Filter::default(), None)?;
        self.blotter = build_blotter(version, &newest);
        self.order_book = self
            .blotter
            .iter()
            .filter(|order| !order.incoming)
            .cloned()
            .collect();
        self.order_rows = newest;
        if let Some(after) = self.follow_after
            && let Some(order) = self.blotter.iter().find(|order| {
                !order.incoming && order.chain_entry_ids.first().is_some_and(|id| *id > after)
            })
        {
            self.follow_after = None;
            self.order_chain = Some(order.root_cl_ord_id.clone());
            self.selected_row = order.chain_entry_ids.first().copied();
            self.pages.clear();
        }
        self.filter.chain = self
            .order_chain
            .as_deref()
            .and_then(|root| chain_rows(&self.blotter, root));
        if self.filter.chain.is_none() {
            self.order_chain = None;
        }
        let rows = self
            .store
            .history(id, &self.filter, self.pages.last().copied().flatten())?;
        if self.pages.is_empty() {
            self.motion.track_entries(id, &rows);
        }
        self.entries = rows;
        Ok(())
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
        let p = self.palette();
        let status = self.status().unwrap_or_default();
        let running = self.sessions.is_running(saved.id);
        self.motion
            .track_seq(saved.id, status.seq.next_sender, status.seq.next_target);

        let (phase_tone, pulsing) = phase_visuals(status.phase);
        let phase_color = phase_tone.colors(&p).0;
        let card = theme::card_frame(&p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            self.session_header_row(ui, saved, &status, phase_tone, pulsing);
            ui.add_space(space::SM);
            self.session_controls(ui, saved, &status, running);
        });
        paint_left_accent(ui, card.response.rect, phase_color, stroke::THICK);

        let notice = if self.notice.is_empty() {
            status.notice.clone()
        } else {
            self.notice.clone()
        };
        self.motion.track_notice(&notice);
        if !notice.is_empty() {
            ui.add_space(space::SM);
            self.notice_banner(ui, &notice);
        }
        ui.add_space(space::SM);
        self.actions(ui);
        ui.add_space(space::SM);
        ui.separator();
    }

    fn session_header_row(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        status: &Status,
        phase_tone: Tone,
        pulsing: bool,
    ) {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            theme::status_beacon(ui, phase_tone.colors(&p).0, pulsing, radius::MD);
            ui.heading(RichText::new(&saved.profile.name).strong().color(p.text));
            kit::badge(ui, &p, phase_tone, status.phase.label());
            ui.separator();
            self.sequence_counter_pill(ui, saved.id, status);
            if self.is_auto_match(saved.id) {
                kit::badge(ui, &p, Tone::Accent, "[AUTO-MATCH]");
            }
            ui.separator();
            self.theme_picker(ui);
            self.layout_picker(ui);
        });
    }

    fn sequence_counter_pill(&self, ui: &mut egui::Ui, id: i64, status: &Status) {
        let p = self.palette();
        let tx_t = theme::flash_factor(self.motion.tx_flash, 550.0);
        let rx_t = theme::flash_factor(self.motion.rx_flash, 550.0);
        let flash = tx_t.max(rx_t);
        let flash_target = if tx_t >= rx_t { p.buy } else { p.rx };
        let fill = theme::lerp_color(p.surface_recessed, flash_target, flash * 0.28);
        let border = theme::lerp_color(p.border, flash_target, flash * 0.85);
        let text_color = theme::lerp_color(p.text, flash_target, flash * 0.75);
        let seq_text = format!(
            "Next TX {:>3}   Next RX {:>3}",
            status.seq.next_sender, status.seq.next_target
        );
        let btn = egui::Button::new(RichText::new(seq_text).monospace().color(text_color))
            .fill(fill)
            .stroke(Stroke::new(stroke::THIN, border))
            .corner_radius(radius::MD);
        if ui
            .add(btn)
            .on_hover_text("Click to edit or reset sequence numbers")
            .clicked()
        {
            egui::Popup::toggle_id(ui.ctx(), Self::session_popup_id(id));
        }
    }

    fn notice_banner(&self, ui: &mut egui::Ui, notice: &str) {
        let p = self.palette();
        let (icon, fg, fill) = notice_style(notice, &p);
        let flash = theme::flash_factor(self.motion.notice_at, 300.0);
        let border = theme::lerp_color(p.border, fg, 0.45 + flash * 0.55);
        let bg = theme::lerp_color(fill, fg, flash * 0.14);
        let frame = egui::Frame::NONE
            .fill(bg)
            .stroke(Stroke::new(stroke::THIN, border))
            .corner_radius(radius::MD)
            .inner_margin(egui::vec2(space::LG, space::SM))
            .shadow(theme::shadow(&p, space::XS, space::MD))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(icon).strong().color(fg));
                    ui.label(RichText::new(notice).color(fg));
                });
            });
        paint_left_accent(ui, frame.response.rect, fg, stroke::THICK);
    }

    fn theme_picker(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.label(RichText::new("Theme:").small().color(p.muted));
        let mut theme = self.layout.theme;
        let options = ThemeId::ALL.map(|id| (id, id.label()));
        if kit::segmented(ui, &p, &mut theme, &options) {
            self.set_theme(theme);
        }
    }

    fn layout_picker(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.label(RichText::new("Layout:").small().color(p.muted));
        let mut chosen = None;
        egui::ComboBox::from_id_salt("workspace-layout")
            .selected_text(&self.layout.name)
            .width(field::LG)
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
            self.open_dialog(Dialog::SaveLayout(self.layout.name.clone()));
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        let active = self.active();
        ui.horizontal_wrapped(|ui| {
            for (kind, name, key, button_kind) in [
                (OrderKind::New, "New limit", "Ctrl+N", ButtonKind::Primary),
                (
                    OrderKind::Replace,
                    "Replace",
                    "Ctrl+R",
                    ButtonKind::Secondary,
                ),
                (
                    OrderKind::Cancel,
                    "Cancel order",
                    "Ctrl+K",
                    ButtonKind::Destructive,
                ),
            ] {
                let button = if active {
                    kit::button(&p, button_kind, RichText::new(name).strong())
                } else {
                    egui::Button::new(name)
                };
                if ui.add_enabled(active, button).on_hover_text(key).clicked() {
                    self.open_order(kind, true);
                }
            }
            self.multileg_action_buttons(ui, active);
            if ui
                .add_enabled(active, egui::Button::new("Order list"))
                .clicked()
            {
                self.open_grouped(false);
            }
            if ui
                .add_enabled(active, egui::Button::new("Raw FIX"))
                .on_hover_text("Send raw delimited FIX message (Ctrl+T)")
                .clicked()
            {
                self.open_raw();
            }
        });
    }

    fn multileg_action_buttons(&mut self, ui: &mut egui::Ui, active: bool) {
        let multileg = self
            .selected()
            .is_some_and(|saved| saved.profile.version != Version::Fix42);
        if ui
            .add_enabled(active && multileg, egui::Button::new("MLEG Options"))
            .on_disabled_hover_text("Multileg Options orders (35=AB/AC) require FIX 4.3 or 4.4.")
            .clicked()
        {
            self.open_multileg(MultilegAssetClass::Options, MultilegAction::New);
        }
        if ui
            .add_enabled(active && multileg, egui::Button::new("MLEG Futures"))
            .on_disabled_hover_text("Multileg Futures orders (35=AB/AC) require FIX 4.3 or 4.4.")
            .clicked()
        {
            self.open_multileg(MultilegAssetClass::Futures, MultilegAction::New);
        }
    }

    fn empty_welcome(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        ui.add_space(space::XXL);
        theme::card_frame(&p)
            .inner_margin(space::XXL)
            .show(ui, |ui| {
                ui.set_max_width(field::XXL);
                ui.horizontal(|ui| {
                    theme::status_beacon(ui, p.accent, true, radius::MD);
                    ui.heading(
                        RichText::new("Set up a FIX session")
                            .strong()
                            .color(p.text),
                    );
                });
                ui.add_space(space::SM);
                ui.label(
                    RichText::new(
                        "Add a profile with the FIX version, CompIDs, and TCP address to start testing your OMS.",
                    )
                    .color(p.muted),
                );
                ui.add_space(space::LG);
                if ui
                    .add(kit::button(
                        &p,
                        ButtonKind::Primary,
                        RichText::new("Add profile").strong(),
                    ))
                    .clicked()
                {
                    self.open_dialog(Dialog::Profile(ProfileDraft::default()));
                }
                ui.add_space(space::LG);
                ui.separator();
                ui.add_space(space::SM);
                ui.label(
                    RichText::new(
                        "Shortcuts:  F5 Connect/Stop  ·  Shift+F5 Clean Start  ·  Ctrl+N New Order  ·  Ctrl+F Search",
                    )
                    .small()
                    .monospace()
                    .color(p.muted),
                );
            });
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.view != WorkspaceView::Workstation {
            return;
        }
        let command = |key| ctx.input_mut(|input| input.consume_key(Modifiers::CTRL, key));
        if command(Key::F) {
            self.search_focus = true;
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::F5))
            && let Some(id) = self.selected
        {
            self.trigger_clean_start(id);
            return;
        }
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F5)) {
            self.start_stop();
        }
        if self.order_chain.is_some()
            && !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.show_order_chain(None);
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
                self.open_raw();
            }
        }
    }

    fn smoke_frame(&mut self, ctx: &egui::Context) {
        let Some(smoke) = self.smoke.as_mut() else {
            return;
        };
        if smoke.awaiting_screenshot {
            return;
        }
        if !smoke.exercise_resize {
            smoke.awaiting_screenshot = true;
            let report = Arc::clone(&smoke.report);
            let ctx = ctx.clone();
            ctx.clone().request_screenshot(move |image| {
                report.store(screenshot_has_content(&image), Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            });
            return;
        }
        ctx.request_repaint();
        smoke.frames_in_step += 1;
        if smoke.frames_in_step < 4 {
            return;
        }
        smoke.frames_in_step = 0;
        let step = smoke.step;
        smoke.step += 1;
        match step {
            0 => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true)),
            1 => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false)),
            2 => ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize([1600.0, 960.0].into())),
            3 => ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize([960.0, 600.0].into())),
            4 => ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize([400.0, 300.0].into())),
            5 => ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true)),
            6 => ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false)),
            7 => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            8 => {
                smoke.awaiting_screenshot = true;
                let report = Arc::clone(&smoke.report);
                let ctx = ctx.clone();
                ctx.clone().request_screenshot(move |image| {
                    report.store(screenshot_has_content(&image), Ordering::Relaxed);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                });
            }
            _ => {}
        }
    }

    fn close(&mut self, ctx: &egui::Context) {
        if ctx.input(|input| input.viewport().close_requested()) {
            self.store.lab.stop();
            self.load_panel.coordinator.shutdown();
        }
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

    pub(crate) fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.applied_theme != Some(self.layout.theme) {
            theme::apply_theme(&ctx, self.layout.theme);
            self.applied_theme = Some(self.layout.theme);
        }
        let p = self.palette();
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

        let panel_frame = egui::Frame::NONE
            .fill(p.surface)
            .inner_margin(egui::vec2(space::LG, space::LG))
            .stroke(Stroke::new(stroke::THIN, p.border));

        self.draw_navigation(ui, panel_frame);

        let selected = self.selected().cloned();
        if self.view == WorkspaceView::Workstation
            && let Some(saved) = selected.as_ref()
        {
            self.draw_inspector_panel(ui, panel_frame, saved.profile.version);
        }

        self.draw_test_inspector(ui, panel_frame);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(p.bg)
                    .inner_margin(egui::vec2(space::LG, space::LG)),
            )
            .show(ui, |ui| {
                if self.view == WorkspaceView::Tests {
                    self.tests.results(ui, &self.store.lab, p);
                } else if self.view == WorkspaceView::Load {
                    self.load_panel.show(
                        ui,
                        &self.store,
                        &mut self.sessions,
                        &mut self.profiles,
                        &p,
                    );
                    if self.selected.is_none()
                        && let Some(first) = self.profiles.first()
                    {
                        self.select(first.id);
                    }
                } else if let Some(saved) = selected {
                    self.session_bar(ui, &saved);
                    self.timeline(ui, &saved);
                } else {
                    self.empty_welcome(ui);
                }
            });

        self.draw_dock_overlay(&ctx);
        self.show_dialog(&ctx);
        self.smoke_frame(&ctx);
        let animating = self.sessions.count() > 0
            || self.load_panel.coordinator.is_running()
            || self.load_panel.coordinator.has_connected_sessions()
            || self.motion.is_active()
            || self.inspector.dragging
            || self.profiles.is_empty();
        ctx.request_repaint_after(Duration::from_millis(if animating { 28 } else { 125 }));
    }

    fn draw_test_inspector(&mut self, ui: &mut egui::Ui, panel_frame: egui::Frame) {
        if self.view == WorkspaceView::Tests {
            self.tests.sync(&self.store.lab);
            let p = self.palette();
            egui::Panel::right("test_evidence")
                .frame(panel_frame)
                .resizable(true)
                .default_size(field::XXL)
                .size_range(field::XL..=dialog::MD)
                .show(ui, |ui| self.tests.evidence(ui, &self.store.lab, p));
        }
    }
    fn draw_inspector_panel(
        &mut self,
        ui: &mut egui::Ui,
        panel_frame: egui::Frame,
        version: Version,
    ) {
        match self.layout.inspector_dock {
            InspectorDock::Right => {
                let right_resp = egui::Panel::right("inspector")
                    .frame(panel_frame)
                    .resizable(true)
                    .default_size(self.layout.right_width)
                    .size_range(field::XL..=dialog::MD)
                    .show(ui, |ui| self.docked_inspector(ui, version));
                self.layout.right_width = right_resp.response.rect.width();
            }
            InspectorDock::Bottom => {
                let bot_resp = egui::Panel::bottom("inspector")
                    .frame(panel_frame)
                    .resizable(true)
                    .default_size(self.layout.bottom_height)
                    .size_range(panel::SM..=panel::LG)
                    .show(ui, |ui| self.docked_inspector(ui, version));
                self.layout.bottom_height = bot_resp.response.rect.height();
            }
        }
    }

    fn draw_dock_overlay(&self, ctx: &egui::Context) {
        if !self.inspector.dragging {
            return;
        }
        let p = self.palette();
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
            radius::LG,
            theme::with_alpha(p.accent, 36),
            Stroke::new(stroke::THICK, p.accent),
            egui::StrokeKind::Inside,
        );
    }
}

fn phase_visuals(phase: Phase) -> (Tone, bool) {
    match phase {
        Phase::Link(State::Active) => (Tone::Positive, true),
        Phase::Listening => (Tone::Info, true),
        Phase::Stopped | Phase::Link(State::Disconnected) => (Tone::Negative, false),
        Phase::Starting | Phase::Link(_) => (Tone::Warning, true),
    }
}

fn paint_left_accent(ui: &egui::Ui, rect: egui::Rect, color: Color32, width: f32) {
    let strip = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + 2.0),
        egui::pos2(rect.left() + width, rect.bottom() - 2.0),
    );
    ui.painter().rect_filled(strip, radius::SM, color);
}

fn notice_style(notice: &str, p: &Palette) -> (&'static str, Color32, Color32) {
    let lower = notice.to_ascii_lowercase();
    if lower.contains("not confirmed")
        || lower.contains("failed")
        || lower.contains("error")
        || lower.contains("cannot")
        || lower.contains("reject")
        || lower.contains("closed")
    {
        ("✕", p.sell_bright, p.sell_fill)
    } else if lower.contains("stopping")
        || lower.contains("armed")
        || lower.contains("skipped")
        || lower.contains("disconnect")
    {
        ("⚠", p.warn, p.warn_fill)
    } else if lower.contains("complete")
        || lower.contains("sent")
        || lower.contains("copied")
        || lower.contains("saved")
        || lower.contains("reset")
        || lower.contains("auto-match")
        || lower.contains("cleared")
    {
        ("✓", p.buy, p.buy_fill)
    } else {
        ("●", p.rx, p.rx_fill)
    }
}

#[cfg(test)]
mod verification;

fn screenshot_has_content(image: &egui::ColorImage) -> bool {
    image.pixels.first().is_some_and(|first| {
        image
            .pixels
            .iter()
            .filter(|pixel| *pixel != first)
            .take(1024)
            .count()
            == 1024
    })
}

fn purge_interval(done: bool) -> Duration {
    if done {
        Duration::from_secs(30)
    } else {
        Duration::from_millis(125)
    }
}
