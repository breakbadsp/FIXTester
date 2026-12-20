use std::collections::BTreeMap;
use std::path::PathBuf;

use egui::{self, Color32, Pos2, Rect, RichText, Stroke, Vec2};
use fix_session::Role;
use fixtester_desktop::design::{control, dialog, field, font, panel, radius, space, stroke};
use fixtester_desktop::load::capacity::Capacity;
use fixtester_desktop::load::{
    BatchingConfig, BenchmarkReport, BrokerCancelPolicy, BrokerReplacePolicy, CaptureMode,
    DmaReport, FastBrokerConfig, HistogramBucket, InjectionMode, LifecycleTrigger, LoadConfig,
    LoadCoordinator, LoadGlobals, LoadGlobalsBook, LoadPreset, LoadStatus, OrderMixConfig,
    PartialSplit, Quantiles, ScheduleKind, SideMix, SmokeTestReport, StepSummary, WarningSeverity,
    fmt_secs, fmt_time_delta, fmt_us, globals as load_globals, report as load_report,
};
use fixtester_desktop::store::{SavedProfile, Store};
use fixtester_desktop::transport::Sessions;

use super::kit::{self, ButtonKind, Tone};
use super::theme::Palette;

pub(super) struct LoadPanelState {
    pub(super) coordinator: LoadCoordinator,
    pub(super) config: LoadConfig,
    pub(super) presets: Vec<LoadPreset>,
    pub(super) selected_preset: usize,
    globals: LoadGlobalsBook,
    global_label: String,
    pub(super) reports: Vec<BenchmarkReport>,
    pub(super) selected_report_id: Option<String>,
    pub(super) baseline_report_id: Option<String>,
    pub(super) notice: String,
    pub(super) notice_error: bool,
    pub(super) was_running: bool,
    pub(super) initialized: bool,
    smoke_dismissed_at: Option<u64>,
    guide_search: Option<String>,
    history_profile: Option<i64>,
    chart_dir: Option<tempfile::TempDir>,
    export: Option<std::thread::JoinHandle<fixtester_desktop::Result<PathBuf>>>,
    pub(super) sla_p99_text: String,
    pub(super) sla_rate_text: String,
    pub(super) sla_rej_text: String,
    pub(super) sla_unacked_text: String,
}

impl Default for LoadPanelState {
    fn default() -> Self {
        let config = LoadConfig::default();
        Self {
            coordinator: LoadCoordinator::default(),
            sla_p99_text: config
                .sla
                .max_p99_ack_us
                .map_or_else(String::new, |v| v.to_string()),
            sla_rate_text: config
                .sla
                .min_sustained_rate_pct
                .map_or_else(String::new, |v| format!("{v:.0}")),
            sla_rej_text: config
                .sla
                .max_reject_pct
                .map_or_else(String::new, |v| format!("{v:.1}")),
            sla_unacked_text: config
                .sla
                .max_unacked
                .map_or_else(String::new, |v| v.to_string()),
            config,
            presets: Vec::new(),
            selected_preset: 0,
            globals: LoadGlobalsBook::default(),
            global_label: String::new(),
            reports: Vec::new(),
            selected_report_id: None,
            baseline_report_id: None,
            notice: String::new(),
            notice_error: false,
            was_running: false,
            initialized: false,
            smoke_dismissed_at: None,
            guide_search: None,
            history_profile: None,
            chart_dir: None,
            export: None,
        }
    }
}

impl LoadPanelState {
    pub(super) fn refresh_lists(&mut self, store: &Store) {
        self.presets = load_report::list_presets(store).unwrap_or_default();
        self.refresh_globals(store);
        match load_report::list_reports(store) {
            Ok(reports) => self.reports = reports,
            Err(err) => self.set_err(err.to_string()),
        }
        self.initialized = true;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        sessions: &mut Sessions,
        profiles: &mut Vec<SavedProfile>,
        p: &Palette,
    ) {
        if !self.initialized {
            self.refresh_lists(store);
            if let Some(group) = self.globals.default_group().cloned() {
                self.apply_global(&group);
            }
        }
        let status = self.coordinator.status();
        if self.was_running && !status.running {
            self.refresh_lists(store);
            if let Some(rep) = &status.latest_report {
                self.history_profile = None;
                self.selected_report_id = Some(rep.id.clone());
            }
        }
        self.was_running = status.running;
        self.poll_export(ui);

        ui.horizontal(|ui| {
            ui.heading(
                RichText::new("Load & Benchmark Studio")
                    .size(font::DISPLAY)
                    .strong()
                    .color(p.accent),
            );
            ui.add_space(space::MD);
            let tone = if status.running {
                Tone::Positive
            } else {
                Tone::Neutral
            };
            kit::badge(ui, p, tone, &status.phase);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Guide").clicked() {
                    self.guide_search = Some(String::new());
                }
                if !self.notice.is_empty() {
                    ui.add_space(space::MD);
                    let col = if self.notice_error {
                        p.sell_bright
                    } else {
                        p.buy
                    };
                    ui.label(RichText::new(&self.notice).color(col));
                }
            });
        });
        self.draw_guide(ui.ctx(), p);
        ui.add_space(space::SM);

        let avail = ui.available_size();
        let left_w = (avail.x * 0.36).clamp(320.0, 440.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, avail.y - 4.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    self.draw_setup_column(ui, store, sessions, profiles, &status, p);
                },
            );
            ui.separator();
            ui.allocate_ui_with_layout(
                Vec2::new((avail.x - left_w - 16.0).max(280.0), avail.y - 4.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    self.draw_report_column(ui, store, &status, p);
                },
            );
        });
    }

    fn draw_guide(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(search) = &mut self.guide_search else {
            return;
        };
        let mut open = true;
        egui::Window::new("Load Testing Guide")
            .open(&mut open)
            .collapsible(false)
            .default_size(Vec2::splat(dialog::MD))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let label = ui.label("Search guide");
                    ui.text_edit_singleline(search).labelled_by(label.id);
                });
                let query = search.trim().to_lowercase();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut found = false;
                        for section in include_str!("../load/guide.txt").split("\n\n") {
                            if !query.is_empty() && !section.to_lowercase().contains(&query) {
                                continue;
                            }
                            found = true;
                            let mut lines = section.lines();
                            ui.add_space(space::MD);
                            ui.label(
                                RichText::new(lines.next().unwrap_or_default())
                                    .strong()
                                    .color(p.accent),
                            );
                            for line in lines {
                                ui.label(line);
                                ui.add_space(space::SM);
                            }
                        }
                        if !found {
                            ui.label("No matching sections. Try another term.");
                        }
                    });
            });
        if !open || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.guide_search = None;
        }
    }

    fn draw_setup_column(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        sessions: &mut Sessions,
        profiles: &mut Vec<SavedProfile>,
        status: &LoadStatus,
        p: &Palette,
    ) {
        let ready = self.draw_session_summary(ui, profiles, sessions, status, p);
        self.draw_action_header(ui, store, ready, status, p);
        ui.add_space(space::SM);
        let locked = status.running || !status.connected_profile_ids.is_empty();
        egui::ScrollArea::vertical()
            .id_salt("load_setup_scroll")
            .show(ui, |ui| {
                ui.add_enabled_ui(!locked, |ui| {
                    self.draw_topology_section(ui, store, sessions, profiles, status, p);
                });
                self.draw_schedule_section(ui, p);
                self.draw_batching_section(ui, p);
                self.draw_order_mix_section(ui, store, p);
                self.draw_broker_section(ui, p);
                self.draw_sla_section(ui, p);
            });
    }

    #[allow(clippy::too_many_lines)]
    fn draw_session_summary(
        &mut self,
        ui: &mut egui::Ui,
        profiles: &[SavedProfile],
        sessions: &mut Sessions,
        status: &LoadStatus,
        p: &Palette,
    ) -> bool {
        let mut busy_ids = Vec::new();
        let mut busy_names = Vec::new();
        let mut selected = false;
        egui::ScrollArea::vertical()
            .id_salt("load_selected")
            .max_height(panel::XS)
            .show(ui, |ui| {
                for (role, label, ids) in [
                    (
                        Role::Initiator,
                        "Send orders",
                        &mut self.config.initiator_profile_ids,
                    ),
                    (
                        Role::Acceptor,
                        "Receive orders",
                        &mut self.config.acceptor_profile_ids,
                    ),
                ] {
                    ids.retain(|id| {
                        profiles
                            .iter()
                            .any(|pr| pr.id == *id && pr.profile.role == role)
                    });
                    let names = profiles
                        .iter()
                        .filter(|pr| ids.contains(&pr.id))
                        .map(|pr| pr.profile.name.as_str())
                        .collect::<Vec<_>>();
                    selected |= !ids.is_empty();
                    for pr in profiles
                        .iter()
                        .filter(|pr| ids.contains(&pr.id) && sessions.is_running(pr.id))
                    {
                        busy_ids.push(pr.id);
                        busy_names.push(pr.profile.name.as_str());
                    }
                    let summary = if names.is_empty() {
                        "None".into()
                    } else {
                        names.join(", ")
                    };
                    ui.label(format!("{label}: {summary}"));
                }
            });
        let connected = !status.connected_profile_ids.is_empty();
        let inactive: Vec<_> = status
            .sessions
            .iter()
            .filter(|s| !s.active)
            .map(|s| format!("{} ({})", s.name, s.state))
            .collect();
        if !busy_names.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    p.warn,
                    format!(
                        "Stop {} in Workstation or deselect below.",
                        busy_names.join(", ")
                    ),
                );
                if ui.small_button("Stop in Workstation").clicked() {
                    for id in &busy_ids {
                        sessions.stop(*id);
                    }
                    self.set_ok("Stopping Workstation sessions…".into());
                }
            });
        } else if connected && !inactive.is_empty() {
            ui.colored_label(
                p.warn,
                format!(
                    "Waiting for FIX Logon: {}. Tests stay blocked until Active.",
                    inactive.join(", ")
                ),
            );
        } else if connected {
            ui.colored_label(
                p.buy,
                "FIX sessions are Active and ready for repeated runs.",
            );
        } else if !selected {
            ui.label("Select at least one FIX session below.");
        }
        if !status.sessions.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for s in &status.sessions {
                    let tone = if s.active {
                        Tone::Positive
                    } else if s.state == "Error" || s.state == "Disconnected" {
                        Tone::Negative
                    } else {
                        Tone::Warning
                    };
                    kit::badge(
                        ui,
                        p,
                        tone,
                        &format!(
                            "{}: {} ({}/{})",
                            s.name, s.state, s.next_sender, s.next_target
                        ),
                    );
                }
            });
        }
        selected && busy_names.is_empty() && (!connected || inactive.is_empty())
    }

    #[allow(clippy::too_many_lines)]
    fn draw_action_header(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        ready: bool,
        status: &LoadStatus,
        p: &Palette,
    ) {
        ui.horizontal(|ui| {
            let cur_name = self
                .presets
                .get(self.selected_preset)
                .map_or("Preset", |pr| pr.name.as_str());
            egui::ComboBox::from_id_salt("lt_preset_cb")
                .selected_text(cur_name)
                .width(field::LG)
                .show_ui(ui, |ui| {
                    for (idx, preset) in self.presets.iter().enumerate() {
                        ui.selectable_value(&mut self.selected_preset, idx, &preset.name);
                    }
                });
            if ui.button("Load").clicked()
                && let Some(pr) = self.presets.get(self.selected_preset).cloned()
            {
                let inits = self.config.initiator_profile_ids.clone();
                let accs = self.config.acceptor_profile_ids.clone();
                self.config = pr.config;
                self.config.initiator_profile_ids = inits;
                self.config.acceptor_profile_ids = accs;
                if self.config.dma {
                    self.config.orders.replace_pct = 0;
                    self.config.orders.cancel_pct = 0;
                }
                self.sync_sla_texts();
                self.set_ok(format!("Loaded preset '{}'.", pr.name));
            }
            if ui.button("Save").clicked() {
                self.apply_sla_texts();
                let preset = LoadPreset {
                    name: self.config.name.clone(),
                    config: self.config.clone(),
                };
                match load_report::save_preset(store, &preset) {
                    Ok(()) => {
                        self.presets = load_report::list_presets(store).unwrap_or_default();
                        self.set_ok(format!("Saved preset '{}'.", preset.name));
                    }
                    Err(err) => self.set_err(err.to_string()),
                }
            }
        });
        ui.add_space(space::SM);
        let connected = !status.connected_profile_ids.is_empty();
        let has_init = !self.config.initiator_profile_ids.is_empty();
        ui.horizontal(|ui| {
            if connected {
                if ui
                    .add_enabled(
                        !status.running,
                        kit::button(p, ButtonKind::Destructive, RichText::new("Disconnect")),
                    )
                    .on_hover_text("Log out and close persistent Load Studio FIX sessions.")
                    .clicked()
                {
                    self.coordinator.disconnect_sessions();
                    self.set_ok("Load Studio sessions disconnected.".into());
                }
            } else {
                let can_connect = !status.running
                    && (!self.config.initiator_profile_ids.is_empty()
                        || !self.config.acceptor_profile_ids.is_empty())
                    && ready;
                if ui
                    .add_enabled(can_connect, egui::Button::new("Connect Sessions"))
                    .on_hover_text(
                        "Connect and hold selected FIX sessions Active across repeated runs.",
                    )
                    .clicked()
                {
                    match self.coordinator.connect_sessions(
                        store,
                        &self.config.initiator_profile_ids,
                        &self.config.acceptor_profile_ids,
                    ) {
                        Ok(()) => self.set_ok("Load Studio sessions connecting…".into()),
                        Err(err) => self.set_err(err.to_string()),
                    }
                }
            }
            if ui
                .add_enabled(
                    !status.running && ready && has_init,
                    egui::Button::new("Smoke Test (1/sym)"),
                )
                .on_hover_text(
                    "Send 1 test order per symbol to verify FIX connectivity and DMA routing.",
                )
                .clicked()
            {
                self.smoke_clicked(store);
            }
        });
        ui.add_space(space::SM);
        ui.horizontal(|ui| {
            if status.running {
                if ui
                    .add(kit::button(
                        p,
                        ButtonKind::Secondary,
                        RichText::new("Stop (Drain)").strong(),
                    ))
                    .clicked()
                {
                    self.coordinator.stop(false);
                    self.set_ok("Draining in-flight orders…".into());
                }
                if ui
                    .add(kit::button(
                        p,
                        ButtonKind::Destructive,
                        RichText::new("Abort").strong(),
                    ))
                    .clicked()
                {
                    self.coordinator.stop(true);
                    self.set_ok("Aborting load test…".into());
                }
            } else if ui
                .add_enabled_ui(ready, |ui| {
                    ui.add_sized(
                        [ui.available_width(), control::HEIGHT],
                        kit::button(
                            p,
                            ButtonKind::Primary,
                            RichText::new("Start Load Test").strong(),
                        ),
                    )
                })
                .inner
                .clicked()
            {
                self.start_clicked(store);
            }
        });
        ui.checkbox(
            &mut self.config.keep_connected,
            "Keep sessions connected between runs",
        )
        .on_hover_text(
            "Keep FIX sessions Active after a run so you can re-run tests without reconnecting or Clean Start.",
        );
    }

    fn smoke_clicked(&mut self, store: &Store) {
        self.apply_sla_texts();
        if self.config.dma {
            self.config.orders.replace_pct = 0;
            self.config.orders.cancel_pct = 0;
        }
        self.smoke_dismissed_at = None;
        match self
            .coordinator
            .start_smoke_test(store, self.config.clone())
        {
            Ok(()) => {
                self.was_running = true;
                self.set_ok("Smoke test started (1 order per symbol)…".into());
            }
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn start_clicked(&mut self, store: &Store) {
        self.apply_sla_texts();
        if self.config.dma {
            self.config.orders.replace_pct = 0;
            self.config.orders.cancel_pct = 0;
        }
        match self.coordinator.start(store, self.config.clone()) {
            Ok(()) => {
                self.was_running = true;
                self.set_ok("Load benchmark started.".into());
            }
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn create_loopback_pair(
        &mut self,
        store: &Store,
        profiles: &mut Vec<SavedProfile>,
    ) -> fixtester_desktop::Result<()> {
        let pair = store.create_loopback_pair()?;
        *profiles = store.profiles()?;
        self.config.initiator_profile_ids = vec![pair.initiator_id];
        self.config.acceptor_profile_ids = vec![pair.acceptor_id];
        self.set_ok("Loopback pair saved and selected.".into());
        Ok(())
    }

    fn draw_topology_section(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        sessions: &Sessions,
        profiles: &mut Vec<SavedProfile>,
        status: &LoadStatus,
        p: &Palette,
    ) {
        section_frame(ui, p, "1. FIX sessions for this run", |ui| {
            ui.horizontal(|ui| {
                ui.label("Run name:");
                ui.text_edit_singleline(&mut self.config.name);
            });
            if ui.button("Create Loopback Pair").clicked()
                && let Err(error) = self.create_loopback_pair(store, profiles)
            {
                self.set_err(error.to_string());
            }
            ui.small("Save a local FIX 4.4 client and broker and select only this pair.");
            ui.label("Choose either role or both. Each initiator runs the full schedule.");
            for (role, title, explanation, ids) in [
                (
                    Role::Initiator,
                    "Send orders · Initiators",
                    "Connect to the peer and receive execution reports.",
                    &mut self.config.initiator_profile_ids,
                ),
                (
                    Role::Acceptor,
                    "Receive orders · Acceptors",
                    "Listen for orders and send execution reports using the broker rules.",
                    &mut self.config.acceptor_profile_ids,
                ),
            ] {
                ui.add_space(space::SM);
                ui.label(RichText::new(title).strong().color(p.accent));
                ui.label(explanation);
                let mut available = false;
                for saved in profiles.iter().filter(|pr| pr.profile.role == role) {
                    available = true;
                    let profile = &saved.profile;
                    let mut checked = ids.contains(&saved.id);
                    let busy = sessions.is_running(saved.id);
                    let suffix = if sessions.is_stopping(saved.id) {
                        " (stopping in Workstation)"
                    } else if busy {
                        " (running in Workstation)"
                    } else {
                        ""
                    };
                    let live_suffix = status
                        .sessions
                        .iter()
                        .find(|s| s.profile_id == saved.id)
                        .map_or_default(|s| format!(" [{}]", s.state));
                    let label = format!(
                        "{}{}{}\nLocal {} · Peer {} · {}",
                        profile.name,
                        suffix,
                        live_suffix,
                        profile.sender,
                        profile.target,
                        profile.address
                    );
                    if ui.checkbox(&mut checked, label).changed() {
                        toggle_id(ids, saved.id, checked);
                    }
                }
                if !available {
                    ui.label(
                        RichText::new("Create a profile in Sessions -> Add profile.")
                            .color(p.muted),
                    );
                }
            }
        });
    }

    #[allow(clippy::too_many_lines)]
    fn draw_schedule_section(&mut self, ui: &mut egui::Ui, p: &Palette) {
        section_frame(ui, p, "2. Schedule & Pacing", |ui| {
            let mode_idx = match self.config.schedule {
                ScheduleKind::CountInDuration { .. } => 0,
                ScheduleKind::TargetRate { .. } => 1,
                ScheduleKind::StepLadder { .. } => 2,
                ScheduleKind::MaxBurst { .. } => 3,
            };
            let modes = [
                "X Orders in Y Sec",
                "Target Rate (ord/s)",
                "Capacity Step Ladder",
                "Max Burst",
            ];
            let mut next_idx = mode_idx;
            egui::ComboBox::from_id_salt("lt_sched_cb")
                .selected_text(modes[mode_idx])
                .show_ui(ui, |ui| {
                    for (idx, lbl) in modes.iter().enumerate() {
                        ui.selectable_value(&mut next_idx, idx, *lbl);
                    }
                });
            if next_idx != mode_idx {
                self.config.schedule = match next_idx {
                    1 => ScheduleKind::TargetRate {
                        rate_per_sec: 1_000,
                        duration_secs: 10.0,
                    },
                    2 => ScheduleKind::StepLadder {
                        start_rate: 500,
                        end_rate: 5_000,
                        step_rate: 500,
                        step_secs: 5.0,
                        drain_secs: 0.0,
                        stop_at_first_fail: false,
                    },
                    3 => ScheduleKind::MaxBurst { count: 10_000 },
                    _ => ScheduleKind::CountInDuration {
                        count: 5_000,
                        duration_secs: 5.0,
                    },
                };
            }
            match &mut self.config.schedule {
                ScheduleKind::CountInDuration {
                    count,
                    duration_secs,
                } => {
                    ui.horizontal(|ui| {
                        ui.label("Orders:");
                        ui.add(egui::DragValue::new(count).range(1..=10_000_000));
                        ui.label("in sec:");
                        ui.add(
                            egui::DragValue::new(duration_secs)
                                .speed(0.5)
                                .range(0.1..=3600.0),
                        );
                    });
                }
                ScheduleKind::TargetRate {
                    rate_per_sec,
                    duration_secs,
                } => {
                    ui.horizontal(|ui| {
                        ui.label("Rate/s:");
                        ui.add(egui::DragValue::new(rate_per_sec).range(1..=1_000_000));
                        ui.label("for sec:");
                        ui.add(
                            egui::DragValue::new(duration_secs)
                                .speed(0.5)
                                .range(0.1..=3600.0),
                        );
                    });
                }
                ScheduleKind::StepLadder {
                    start_rate,
                    end_rate,
                    step_rate,
                    step_secs,
                    drain_secs,
                    stop_at_first_fail,
                } => {
                    ui.horizontal(|ui| {
                        ui.label("Start:");
                        ui.add(egui::DragValue::new(start_rate).range(1..=1_000_000));
                        ui.label("End:");
                        ui.add(egui::DragValue::new(end_rate).range(1..=1_000_000));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Step:");
                        ui.add(egui::DragValue::new(step_rate).range(1..=500_000));
                        ui.label("Sec/step:");
                        ui.add(
                            egui::DragValue::new(step_secs)
                                .speed(0.5)
                                .range(0.5..=600.0),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("Drain between steps (s):")
                            .on_hover_text("After each step, wait up to this long for its orders to get replies before the next step starts. 0 starts the next step at once.");
                        ui.add(
                            egui::DragValue::new(drain_secs)
                                .speed(0.5)
                                .range(0.0..=600.0),
                        );
                        if *drain_secs <= 0.0 {
                            *stop_at_first_fail = false;
                        }
                        ui.add_enabled(
                            *drain_secs > 0.0,
                            egui::Checkbox::new(stop_at_first_fail, "Stop at first failing step"),
                        )
                        .on_disabled_hover_text("Needs Drain between steps: a step's verdict is final only after it drains.");
                    });
                }
                ScheduleKind::MaxBurst { count } => {
                    ui.horizontal(|ui| {
                        ui.label("Burst orders:");
                        ui.add(egui::DragValue::new(count).range(1..=10_000_000));
                    });
                }
            }
            let mut is_closed = matches!(self.config.injection, InjectionMode::ClosedLoop { .. });
            ui.horizontal(|ui| {
                ui.checkbox(&mut is_closed, "Closed-Loop (Max In-Flight)");
                if is_closed {
                    let cur = match self.config.injection {
                        InjectionMode::ClosedLoop { max_inflight } => max_inflight,
                        InjectionMode::OpenLoop => 512,
                    };
                    let mut val = cur;
                    ui.add(egui::DragValue::new(&mut val).range(1..=100_000));
                    self.config.injection = InjectionMode::ClosedLoop { max_inflight: val };
                } else {
                    self.config.injection = InjectionMode::OpenLoop;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Warmup(s):");
                ui.add(
                    egui::DragValue::new(&mut self.config.warmup_secs)
                        .speed(0.5)
                        .range(0.0..=300.0),
                );
                ui.label("Drain(s):");
                ui.add(
                    egui::DragValue::new(&mut self.config.drain_timeout_secs)
                        .speed(0.5)
                        .range(0.0..=3_600.0),
                )
                .on_hover_text(
                    "Inactivity timeout in seconds while waiting for open orders to finish. Resets whenever new replies arrive; 0 skips waiting.",
                );
            });
            if ui
                .checkbox(&mut self.config.dma, "DMA timing (one sender and one acceptor)")
                .on_hover_text("Measures order forwarding and Ack/fill returns. Supports exact ClOrdID/ExecID matching and automatic correlation when an OMS rewrites IDs; automatically clears and disables Replace % and Cancel %.")
                .changed()
                && self.config.dma
            {
                self.config.orders.replace_pct = 0;
                self.config.orders.cancel_pct = 0;
            }
            if self.config.dma {
                self.config.orders.replace_pct = 0;
                self.config.orders.cancel_pct = 0;
                ui.checkbox(
                    &mut self.config.dma_pending_new,
                    "Measure OMS Pending New (150=A)",
                )
                .on_hover_text(
                    "Time the first Pending New per order. A missing Pending New is allowed.",
                );
            }
        });
    }

    fn draw_batching_section(&mut self, ui: &mut egui::Ui, p: &Palette) {
        section_frame(ui, p, "3. Batching & Transport", |ui| {
            let b: &mut BatchingConfig = &mut self.config.batching;
            ui.horizontal(|ui| {
                ui.label("Batch size:");
                ui.add(egui::DragValue::new(&mut b.batch_size).range(1..=2048));
                ui.label("Flush µs:");
                ui.add(egui::DragValue::new(&mut b.flush_interval_us).range(0..=100_000));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut b.busy_poll, "Busy poll").on_hover_text(
                    "Reduce wakeup latency. Active sessions can use one CPU core each.",
                );
                ui.checkbox(&mut b.tcp_nodelay, "TCP_NODELAY");
                let mut sampled = matches!(b.capture_mode, CaptureMode::Sampled { .. });
                if ui.checkbox(&mut sampled, "Sampled (1/100)").changed() {
                    b.capture_mode = if sampled {
                        CaptureMode::Sampled { every_n: 100 }
                    } else {
                        CaptureMode::Turbo
                    };
                }
            });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn draw_order_mix_section(&mut self, ui: &mut egui::Ui, store: &Store, p: &Palette) {
        let dma = self.config.dma;
        section_frame(ui, p, "4. Initiator Order Mix & Lifecycle", |ui| {
            self.draw_global_groups(ui, store, p);
            let o: &mut OrderMixConfig = &mut self.config.orders;
            ui.horizontal(|ui| {
                ui.label("Symbols:");
                ui.text_edit_singleline(&mut o.symbols);
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut o.random_symbols, "Random");
                let sides = [
                    (SideMix::Mixed, "Mixed"),
                    (
                        SideMix::Buy,
                        fixtester_desktop::status::Side::Buy.status().0,
                    ),
                    (
                        SideMix::Sell,
                        fixtester_desktop::status::Side::Sell.status().0,
                    ),
                ];
                kit::segmented(ui, p, &mut o.side, &sides);
            });
            ui.horizontal(|ui| {
                ui.label("Account (1):");
                ui.add(
                    egui::TextEdit::singleline(&mut o.account)
                        .desired_width(field::SM)
                        .hint_text("Tag 1"),
                )
                .on_hover_text("Optional. Sent as FIX tag 1 (Account).");
                ui.label("Customers:");
                ui.add(
                    egui::TextEdit::singleline(&mut o.customer)
                        .desired_width(field::SM)
                        .hint_text("109 / 448"),
                )
                .on_hover_text(
                    "Optional, comma-separated. New orders rotate through the list. Sent as ClientID (109) in FIX 4.2 or Parties (453/448) in FIX 4.3/4.4.",
                );
            });
            ui.horizontal(|ui| {
                ui.label("Qty:");
                ui.add(egui::DragValue::new(&mut o.qty_min).range(1..=1_000_000));
                ui.label("..");
                ui.add(egui::DragValue::new(&mut o.qty_max).range(1..=1_000_000));
                ui.label("Px:");
                ui.add(
                    egui::DragValue::new(&mut o.price_min)
                        .speed(1.0)
                        .range(0.01..=100_000.0),
                );
                ui.label("..");
                ui.add(
                    egui::DragValue::new(&mut o.price_max)
                        .speed(1.0)
                        .range(0.01..=100_000.0),
                );
            });
            if dma {
                ui.small(
                    RichText::new("Replace & Cancel are cleared and disabled in DMA mode.")
                        .color(p.muted),
                );
            }
            ui.add_enabled_ui(!dma, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Replace %:");
                    ui.add(egui::DragValue::new(&mut o.replace_pct).range(0..=100));
                    ui.label("Qty Δ:");
                    ui.add(egui::DragValue::new(&mut o.replace_qty_delta).range(-10_000..=10_000));
                    ui.label("Bps:");
                    ui.add(egui::DragValue::new(&mut o.replace_price_bps).range(-500..=500));
                });
                ui.horizontal(|ui| {
                    ui.label("Cancel %:");
                    ui.add(egui::DragValue::new(&mut o.cancel_pct).range(0..=100));
                    let triggers = [
                        (LifecycleTrigger::OnAck, "On ack"),
                        (LifecycleTrigger::AfterFirstPartial, "After 1st partial"),
                        (
                            LifecycleTrigger::AfterDelayMs { delay_ms: 10 },
                            "After 10 ms",
                        ),
                    ];
                    kit::segmented(ui, p, &mut o.cancel_trigger, &triggers);
                });
            });
            egui::CollapsingHeader::new("Additional FIX Tags (Optional)")
                .id_salt("lt_extra_tags_hdr")
                .default_open(!o.additional_tags.is_empty())
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Format: Tag=Value;Tag2=Value2 (e.g. 58=LOAD;100=XNAS)")
                            .small()
                            .color(p.muted),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut o.additional_tags)
                            .desired_rows(2)
                            .code_editor(),
                    );
                });
        });
    }

    #[allow(clippy::too_many_lines)]
    fn draw_broker_section(&mut self, ui: &mut egui::Ui, p: &Palette) {
        section_frame(ui, p, "5. Fast-Broker Simulator (Acceptor)", |ui| {
            let b: &mut FastBrokerConfig = &mut self.config.broker;
            ui.horizontal(|ui| {
                ui.checkbox(&mut b.auto_ack, "Auto-Ack");
                ui.checkbox(&mut b.full_fill_remainder, "Full Fill Remainder");
            });
            ui.horizontal(|ui| {
                ui.label("Partials:");
                ui.add(egui::DragValue::new(&mut b.partial_fills).range(0..=20));
                let splits = [
                    (PartialSplit::Equal, "Equal"),
                    (PartialSplit::FixedChunk { qty: 50 }, "Fixed 50"),
                    (PartialSplit::Percent { pct: 25 }, "25% each"),
                ];
                kit::segmented(ui, p, &mut b.partial_split, &splits);
            });
            ui.horizontal(|ui| {
                ui.label("Delay µs:");
                ui.add(egui::DragValue::new(&mut b.venue_delay_min_us).range(0..=5_000_000));
                ui.label("..");
                ui.add(egui::DragValue::new(&mut b.venue_delay_max_us).range(0..=5_000_000));
            });
            ui.horizontal(|ui| {
                ui.label("Rep:");
                let replaces = [
                    (BrokerReplacePolicy::Ack, "Ack"),
                    (BrokerReplacePolicy::Reject, "Reject"),
                ];
                kit::segmented(ui, p, &mut b.replace_policy, &replaces);
                ui.label("Cxl:");
                let cancels = [
                    (BrokerCancelPolicy::Ack, "Ack"),
                    (BrokerCancelPolicy::FillBeforeCancel, "Fill first"),
                    (BrokerCancelPolicy::Reject, "Reject"),
                ];
                kit::segmented(ui, p, &mut b.cancel_policy, &cancels);
            });
            ui.horizontal(|ui| {
                ui.label("Reject %:");
                ui.add(egui::DragValue::new(&mut b.reject_pct).range(0..=100));
                ui.add(egui::TextEdit::singleline(&mut b.reject_text).desired_width(field::MD));
            });
        });
    }

    fn draw_sla_section(&mut self, ui: &mut egui::Ui, p: &Palette) {
        egui::CollapsingHeader::new(RichText::new("6. Optional SLA Thresholds").color(p.accent))
            .id_salt("lt_sla_hdr")
            .show(ui, |ui| {
                if self.config.dma {
                    ui.small("DMA p99 limits (µs). Enable each limit separately.");
                    let sla = &mut self.config.sla;
                    for (name, limit) in [
                        ("Order forward", &mut sla.dma_forward_p99_us),
                        ("Ack return", &mut sla.dma_ack_p99_us),
                        ("All fill returns", &mut sla.dma_fill_p99_us),
                        ("Forward + Ack return", &mut sla.dma_combined_p99_us),
                    ] {
                        ui.horizontal(|ui| {
                            let mut enabled = limit.is_some();
                            if ui.checkbox(&mut enabled, name).changed() {
                                *limit = enabled.then_some(1000);
                            }
                            if let Some(us) = limit {
                                ui.add(egui::DragValue::new(us));
                            }
                        });
                    }
                }
                ui.horizontal(|ui| {
                    ui.label("End-to-end Ack p99 µs:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sla_p99_text).desired_width(field::SM),
                    );
                    ui.label("Min Rate %:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sla_rate_text)
                            .desired_width(field::XS),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Max Rej %:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sla_rej_text).desired_width(field::XS),
                    );
                    ui.label("Max open:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sla_unacked_text)
                            .desired_width(field::XS),
                    );
                });
            });
    }

    fn draw_report_column(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        status: &LoadStatus,
        p: &Palette,
    ) {
        draw_live_bar(ui, status, p);
        if let Some(smoke) = &status.latest_smoke
            && self.smoke_dismissed_at != Some(smoke.started_ms)
        {
            ui.add_space(space::SM);
            if draw_smoke_card(ui, smoke, p) {
                self.smoke_dismissed_at = Some(smoke.started_ms);
            }
        }
        ui.add_space(space::SM);
        self.draw_history(ui);
        self.draw_report_toolbar(ui, store);
        ui.add_space(space::SM);
        let selected = self
            .reports
            .iter()
            .find(|r| Some(&r.id) == self.selected_report_id.as_ref());
        let baseline = self
            .reports
            .iter()
            .find(|r| Some(&r.id) == self.baseline_report_id.as_ref());
        let mut action = ProgressAction::default();
        egui::ScrollArea::vertical()
            .id_salt(("load_report_scroll", &self.selected_report_id))
            .show(ui, |ui| {
                if let Some(report) = selected {
                    action = draw_report_body(ui, report, baseline, &self.reports, p);
                } else {
                    ui.label(RichText::new("Run a load test to see saved reports.").color(p.muted));
                }
            });
        if let Some(id) = action.select_id {
            self.selected_report_id = Some(id);
        }
        if let Some(id) = action.toggle_base_id {
            if self.baseline_report_id.as_deref() == Some(id.as_str()) {
                self.baseline_report_id = None;
            } else {
                self.baseline_report_id = Some(id);
            }
        }
    }

    fn draw_session_filter(&mut self, ui: &mut egui::Ui) {
        let mut sessions = BTreeMap::new();
        for s in self.reports.iter().flat_map(|r| &r.sessions) {
            sessions
                .entry(s.profile_id)
                .or_insert_with(|| format!("{} · {} #{}", s.name, s.role, s.profile_id));
        }
        self.history_profile = self.history_profile.filter(|id| sessions.contains_key(id));
        ui.strong("Run history");
        egui::ComboBox::from_id_salt("lt_history_session")
            .selected_text(
                self.history_profile
                    .map_or("All sessions", |id| sessions[&id].as_str()),
            )
            .width(field::LG)
            .truncate()
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.history_profile, None, "All sessions");
                for (id, label) in sessions {
                    ui.selectable_value(&mut self.history_profile, Some(id), label);
                }
            });
    }

    fn draw_history(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            self.draw_session_filter(ui);
            let runs: Vec<_> = self
                .reports
                .iter()
                .filter(|r| {
                    self.history_profile
                        .is_none_or(|id| r.sessions.iter().any(|s| s.profile_id == id))
                })
                .collect();
            let selected = runs
                .iter()
                .find(|r| Some(&r.id) == self.selected_report_id.as_ref())
                .or_else(|| runs.first());
            self.selected_report_id = selected.map(|r| r.id.clone());
            egui::ComboBox::from_id_salt("lt_rep_sel_cb")
                .selected_text(selected.map_or_else(|| "No saved reports".into(), |r| run_label(r)))
                .width(field::XL)
                .truncate()
                .show_ui(ui, |ui| {
                    for r in &runs {
                        ui.selectable_value(
                            &mut self.selected_report_id,
                            Some(r.id.clone()),
                            run_label(r),
                        );
                    }
                });
            // Times and rates of runs with other schedules differ by design, so only like runs are compared.
            let comparable =
                |r: &BenchmarkReport| selected.is_some_and(|s| s.id != r.id && s.same_workload(r));
            let base = runs
                .iter()
                .find(|r| Some(&r.id) == self.baseline_report_id.as_ref() && comparable(r));
            self.baseline_report_id = base.map(|r| r.id.clone());
            ui.label("Baseline");
            egui::ComboBox::from_id_salt("lt_base_sel_cb")
                .selected_text(base.map_or_else(|| "None".into(), |r| run_label(r)))
                .width(field::LG)
                .truncate()
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.baseline_report_id, None, "None");
                    for r in &runs {
                        if comparable(r) {
                            ui.selectable_value(
                                &mut self.baseline_report_id,
                                Some(r.id.clone()),
                                run_label(r),
                            );
                        }
                    }
                });
        });
    }

    fn draw_report_toolbar(&mut self, ui: &mut egui::Ui, store: &Store) {
        let Some(report) = self
            .reports
            .iter()
            .find(|r| Some(&r.id) == self.selected_report_id.as_ref())
        else {
            return;
        };
        let id = report.id.clone();
        let has_data = report.measurement_version.is_some();
        let interactive = report.has_intervals();
        if let Some(s) = report
            .sessions
            .iter()
            .find(|s| Some(s.profile_id) == self.history_profile)
        {
            ui.small(format!(
                "{} · TX {} · RX {} · {} Acks · {} rejects · {} gaps · {} disconnects",
                s.name, s.tx_msgs, s.rx_msgs, s.acks, s.rejects, s.seq_gaps, s.disconnects
            ));
        }
        ui.horizontal_wrapped(|ui| {
            if self.export.is_some() {
                ui.spinner();
                ui.label("Generating report…");
                return;
            }
            if interactive && ui.button("Explore charts").on_hover_text(
                "Open an offline report in your browser. Select a baseline to compare runs."
            ).clicked() {
                self.export_to_disk(store, id.clone(), "explore");
            }
            for (label, format) in [
                ("Advanced report", "advanced"),
                ("Raw JSON", "raw"),
                ("Export HTML", "html"),
                ("JSON", "json"),
                ("CSV", "csv"),
            ] {
                if !has_data && matches!(format, "advanced" | "raw") {
                    continue;
                }
                if ui.button(label).clicked() {
                    self.export_to_disk(store, id.clone(), format);
                }
            }
            if !has_data {
                ui.small("Summary only");
            }
            if ui
                .button("Delete")
                .on_hover_text("Delete this run and its saved measurements")
                .clicked()
            {
                match load_report::delete_report(store, &id) {
                    Ok(()) => self.refresh_lists(store),
                    Err(err) => self.set_err(err.to_string()),
                }
            }
        });
    }

    fn poll_export(&mut self, ui: &egui::Ui) {
        if let Some(job) = self.export.take() {
            if job.is_finished() {
                match job.join() {
                    Ok(Ok(path)) => self.set_ok(format!("Saved {}", path.display())),
                    Ok(Err(err)) => self.set_err(err.to_string()),
                    Err(_) => self.set_err("Report export stopped unexpectedly.".into()),
                }
            } else {
                self.export = Some(job);
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
    }

    fn export_to_disk(&mut self, store: &Store, id: String, format: &'static str) {
        let connect = store.connector();
        if format == "explore" && self.chart_dir.is_none() {
            match tempfile::tempdir() {
                Ok(dir) => self.chart_dir = Some(dir),
                Err(err) => {
                    self.set_err(err.to_string());
                    return;
                }
            }
        }
        let chart_dir = self.chart_dir.as_ref().map(|dir| dir.path().to_owned());
        let baseline = self
            .reports
            .iter()
            .find(|r| r.has_intervals() && Some(&r.id) == self.baseline_report_id.as_ref())
            .map(|r| r.id.clone());
        let task = std::thread::Builder::new()
            .name("benchmark-export".into())
            .spawn(move || {
                if format == "explore"
                    && let Some(dir) = chart_dir
                {
                    let html = load_report::comparison_html(&connect()?, &id, baseline.as_deref())?;
                    let (mut file, path) = tempfile::Builder::new()
                        .prefix("fixtester-charts-")
                        .suffix(".html")
                        .tempfile_in(dir)?
                        .keep()
                        .map_err(|e| e.error)?;
                    std::io::Write::write_all(&mut file, html.as_bytes())?;
                    drop(file);
                    let opener = if cfg!(target_os = "macos") {
                        "open"
                    } else {
                        "xdg-open"
                    };
                    if !std::process::Command::new(opener)
                        .arg(&path)
                        .status()
                        .is_ok_and(|s| s.success())
                    {
                        return Err(fixtester_desktop::invalid(format!(
                            "Open {} in a browser.",
                            path.display()
                        )));
                    }
                    return Ok(path);
                }
                let (filename, _, bytes) = load_report::export_report(&connect()?, &id, format)?;
                let path = std::env::current_dir()?.join(filename);
                std::fs::write(&path, bytes)?;
                Ok(path)
            });
        match task {
            Ok(job) => self.export = Some(job),
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn apply_sla_texts(&mut self) {
        self.config.sla.max_p99_ack_us = self.sla_p99_text.trim().parse().ok();
        self.config.sla.min_sustained_rate_pct = self.sla_rate_text.trim().parse().ok();
        self.config.sla.max_reject_pct = self.sla_rej_text.trim().parse().ok();
        self.config.sla.max_unacked = self.sla_unacked_text.trim().parse().ok();
    }

    fn sync_sla_texts(&mut self) {
        self.sla_p99_text = self
            .config
            .sla
            .max_p99_ack_us
            .map_or_else(String::new, |v| v.to_string());
        self.sla_rate_text = self
            .config
            .sla
            .min_sustained_rate_pct
            .map_or_else(String::new, |v| format!("{v:.0}"));
        self.sla_rej_text = self
            .config
            .sla
            .max_reject_pct
            .map_or_else(String::new, |v| format!("{v:.1}"));
        self.sla_unacked_text = self
            .config
            .sla
            .max_unacked
            .map_or_else(String::new, |v| v.to_string());
    }

    fn refresh_globals(&mut self, store: &Store) {
        match load_globals::load_book(store) {
            Ok(book) => self.globals = book,
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn apply_global(&mut self, group: &LoadGlobals) {
        group.apply_to(&mut self.config.orders);
        self.global_label.clone_from(&group.label);
    }

    /// Symbols, customers, account, and extra tags saved once and copied into this test on demand.
    fn draw_global_groups(&mut self, ui: &mut egui::Ui, store: &Store, p: &Palette) {
        ui.horizontal(|ui| {
            ui.label("Global group:")
                .on_hover_text("Copies saved Symbols, Customers, Account, and Additional FIX Tags into this test. Edits here change only this test.");
            if let Some(group) = self.global_picker(ui) {
                self.apply_global(&group);
                self.set_ok(format!("Applied global group '{}'.", group.label));
            }
            let stored = self.globals.group(&self.global_label).cloned();
            let is_default = self.globals.default_label == self.global_label;
            let make_default = ui
                .add_enabled(
                    stored.is_some() && !is_default,
                    egui::Button::new("Make default"),
                )
                .on_hover_text("New tests and built-in presets start from the default group. The first group saved becomes the default.")
                .clicked();
            let delete = ui
                .add_enabled(stored.is_some(), egui::Button::new("Delete"))
                .clicked();
            if let Some(group) = stored {
                let label = group.label.clone();
                if make_default {
                    let saved = load_globals::save_group(store, group, true);
                    self.finish_global_write(store, saved, format!("'{label}' is now the default global group."));
                } else if delete {
                    let deleted = load_globals::delete_group(store, &label);
                    self.finish_global_write(store, deleted, format!("Deleted global group '{label}'."));
                    self.global_label.clear();
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.global_label)
                    .desired_width(field::MD)
                    .hint_text("Group label"),
            );
            if ui
                .button("Save to group")
                .on_hover_text("Saves this test's Symbols, Customers, Account, and Additional FIX Tags under the label.")
                .clicked()
            {
                let group = LoadGlobals::from_orders(&self.global_label, &self.config.orders);
                let label = group.label.clone();
                let saved = load_globals::save_group(store, group, false);
                self.finish_global_write(store, saved, format!("Saved global group '{label}'."));
            }
        });
        ui.label(
            RichText::new("(default) marks the default for new tests")
                .small()
                .color(p.muted),
        );
        ui.separator();
    }

    fn global_picker(&self, ui: &mut egui::Ui) -> Option<LoadGlobals> {
        let shown = if self.global_label.is_empty() {
            "None"
        } else {
            self.global_label.as_str()
        };
        let mut picked = None;
        egui::ComboBox::from_id_salt("lt_globals_cb")
            .selected_text(shown)
            .width(field::MD)
            .show_ui(ui, |ui| {
                for group in &self.globals.groups {
                    let star = if group.label == self.globals.default_label {
                        " (default)"
                    } else {
                        ""
                    };
                    let text = format!("{}{star}", group.label);
                    if ui
                        .selectable_label(group.label == self.global_label, text)
                        .clicked()
                    {
                        picked = Some(group.clone());
                    }
                }
            });
        picked
    }

    fn finish_global_write(
        &mut self,
        store: &Store,
        result: fixtester_desktop::Result<()>,
        done: String,
    ) {
        match result {
            Ok(()) => {
                self.refresh_lists(store);
                self.set_ok(done);
            }
            Err(err) => self.set_err(err.to_string()),
        }
    }

    fn set_ok(&mut self, msg: String) {
        self.notice = msg;
        self.notice_error = false;
    }

    fn set_err(&mut self, msg: String) {
        self.notice = msg;
        self.notice_error = true;
    }
}

fn run_label(r: &BenchmarkReport) -> String {
    let mut buffer = [0; 21];
    let time = fix_codec::write_utc_timestamp(fix_codec::UtcMillis(r.started_ms), &mut buffer);
    let dur_part = r
        .total_test_secs()
        .map_or_else(String::new, |s| format!(" · {}", fmt_secs(s)));
    format!(
        "{} UTC · {}{} · {:.0}/s · {}",
        String::from_utf8_lossy(time),
        r.name,
        dur_part,
        r.sustained_orders_per_sec,
        r.status
    )
}

fn toggle_id(list: &mut Vec<i64>, id: i64, checked: bool) {
    if checked {
        if !list.contains(&id) {
            list.push(id);
        }
    } else {
        list.retain(|&x| x != id);
    }
}

fn section_frame(
    ui: &mut egui::Ui,
    p: &Palette,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    egui::Frame::NONE
        .fill(p.surface_recessed)
        .stroke(Stroke::new(stroke::THIN, p.border))
        .corner_radius(radius::MD)
        .inner_margin(space::MD)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().small().color(p.accent));
            ui.add_space(space::SM);
            add_contents(ui);
        });
    ui.add_space(space::SM);
}

#[allow(clippy::too_many_lines)]
fn draw_smoke_card(ui: &mut egui::Ui, smoke: &SmokeTestReport, p: &Palette) -> bool {
    let mut dismissed = false;
    let accent = if smoke.passed { p.buy } else { p.sell_bright };
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(Stroke::new(stroke::THIN, accent))
        .corner_radius(radius::MD)
        .inner_margin(space::MD)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Smoke Test (1 order per symbol)")
                        .strong()
                        .color(p.accent),
                );
                let tone = if smoke.passed {
                    Tone::Positive
                } else {
                    Tone::Negative
                };
                kit::badge(ui, p, tone, if smoke.passed { "PASS" } else { "FAIL" });
                ui.label(
                    RichText::new(fmt_secs(
                        smoke.completion_secs.unwrap_or(smoke.duration_secs),
                    ))
                    .monospace()
                    .small()
                    .color(p.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Dismiss").clicked() {
                        dismissed = true;
                    }
                });
            });
            ui.label(&smoke.summary);
            if let Some(diag) = &smoke.dma_diagnostics
                && (diag.has_errors() || diag.has_translations() || diag.oms_rejected_orders > 0)
            {
                let col = if diag.has_errors() { p.warn } else { p.muted };
                ui.label(RichText::new(diag.summary()).small().color(col));
            }
            if !smoke.orders.is_empty() {
                ui.add_space(space::SM);
                egui::ScrollArea::horizontal()
                    .id_salt("lt_smoke_tbl")
                    .show(ui, |ui| {
                        egui::Grid::new("lt_smoke_grid")
                            .striped(true)
                            .spacing([space::MD, space::XS])
                            .show(ui, |ui| {
                                ui.label(RichText::new("Symbol").small().color(p.muted));
                                ui.label(RichText::new("ClOrdID").small().color(p.muted));
                                ui.label(RichText::new("Side").small().color(p.muted));
                                ui.label(RichText::new("Qty").small().color(p.muted));
                                ui.label(RichText::new("Status").small().color(p.muted));
                                ui.label(RichText::new("New->Ack").small().color(p.muted));
                                ui.label(RichText::new("New->Fill").small().color(p.muted));
                                if smoke.dma {
                                    ui.label(RichText::new("DMA Fwd").small().color(p.muted));
                                    ui.label(RichText::new("DMA Ack").small().color(p.muted));
                                    ui.label(RichText::new("DMA Fill").small().color(p.muted));
                                }
                                ui.label(RichText::new("Note").small().color(p.muted));
                                ui.end_row();
                                for o in &smoke.orders {
                                    ui.monospace(&o.symbol);
                                    ui.monospace(&o.cl_ord_id);
                                    ui.label(&o.side);
                                    ui.monospace(o.qty.to_string());
                                    let st_col = match o.status.as_str() {
                                        "Filled" | "Acked" => p.buy,
                                        "Rejected" => p.sell_bright,
                                        _ => p.warn,
                                    };
                                    ui.label(RichText::new(&o.status).strong().color(st_col));
                                    ui.monospace(o.ack_us.map_or_else(|| "—".into(), fmt_us));
                                    ui.monospace(o.fill_us.map_or_else(|| "—".into(), fmt_us));
                                    if smoke.dma {
                                        ui.monospace(
                                            o.dma_forward_us.map_or_else(|| "—".into(), fmt_us),
                                        );
                                        ui.monospace(
                                            o.dma_ack_return_us.map_or_else(|| "—".into(), fmt_us),
                                        );
                                        ui.monospace(
                                            o.dma_fill_return_us.map_or_else(|| "—".into(), fmt_us),
                                        );
                                    }
                                    if let Some(rej) = &o.reject_reason {
                                        ui.label(RichText::new(rej).color(p.sell_bright));
                                    } else if let Some(brk_id) = &o.broker_cl_ord_id {
                                        ui.label(
                                            RichText::new(format!("Street 11={brk_id}"))
                                                .small()
                                                .color(p.muted),
                                        );
                                    } else if o.dma_translated {
                                        ui.label(
                                            RichText::new("OMS ExecID mapped")
                                                .small()
                                                .color(p.muted),
                                        );
                                    } else {
                                        ui.label("");
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            }
        });
    dismissed
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
fn draw_live_bar(ui: &mut egui::Ui, status: &LoadStatus, p: &Palette) {
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(Stroke::new(stroke::THIN, p.border))
        .corner_radius(radius::MD)
        .inner_margin(space::MD)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{}  ·  {:.0} ord/s  ·  {:.1}s",
                        status.phase, status.current_rate, status.elapsed_secs
                    ))
                    .monospace()
                    .strong()
                    .color(p.accent),
                );
            });
            let frac = if status.running
                && (status.phase == "Draining" || status.phase == "Smoke Draining")
                && status.orders_sent > 0
            {
                let done = status.orders_sent.saturating_sub(status.inflight);
                (done as f32 / status.orders_sent as f32).clamp(0.0, 1.0)
            } else if status.planned_orders > 0 {
                (status.orders_sent as f32 / status.planned_orders as f32).clamp(0.0, 1.0)
            } else if status.running {
                0.5
            } else {
                0.0
            };
            ui.add(egui::ProgressBar::new(frac).desired_height(8.0));
            if let Some(err) = &status.last_error {
                ui.label(RichText::new(format!("Error: {err}")).color(p.sell_bright));
            } else {
                if !status.waiting_for.is_empty() {
                    let wait_col = if status.phase.contains("Draining")
                        || status.phase == "Waiting for FIX"
                    {
                        p.warn
                    } else {
                        p.accent
                    };
                    ui.label(RichText::new(&status.waiting_for).small().strong().color(wait_col));
                }
                let dma_part = if status.dma {
                    format!(
                        " · Broker Rx/Tx {}/{} · DMA Matched Fwd/Ack/Fill {}/{}/{}",
                        status.broker_received,
                        status.broker_sent,
                        status.dma_forward_matched,
                        status.dma_ack_matched,
                        status.dma_fill_matched
                    )
                } else if status.broker_received > 0 || status.broker_sent > 0 {
                    format!(
                        " · Broker Rx/Tx {}/{}",
                        status.broker_received, status.broker_sent
                    )
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!(
                        "Sent {}/{} · Ack {} · Part {} · Full {} · Rep {} · Cxl {} · Rej {} · InFlight {}{} · Live p50/p99/p99.9 {}/{}/{}",
                        status.orders_sent,
                        status.planned_orders,
                        status.acked,
                        status.partial_fills,
                        status.full_fills,
                        status.replaces_sent,
                        status.cancels_sent,
                        status.rejected,
                        status.inflight,
                        dma_part,
                        fmt_us(status.latest_p50_us),
                        fmt_us(status.latest_p99_us),
                        fmt_us(status.latest_p99_9_us),
                    ))
                    .monospace()
                    .small()
                    .color(p.muted),
                );
            }
            if status.running {
                draw_capacity_ladder(
                    ui,
                    &status.capacity_ladder,
                    status.capacity.as_ref(),
                    "lt_live_capacity",
                    p,
                );
            }
        });
}

#[derive(Default)]
struct ProgressAction {
    select_id: Option<String>,
    toggle_base_id: Option<String>,
}

#[allow(clippy::too_many_lines)]
fn draw_report_body(
    ui: &mut egui::Ui,
    report: &BenchmarkReport,
    baseline: Option<&BenchmarkReport>,
    reports: &[BenchmarkReport],
    p: &Palette,
) -> ProgressAction {
    // 1. Warnings
    if report.warnings.is_empty() {
        ui.label(
            RichText::new("No anomalies detected — zero pacing slips, zero backpressure stalls, zero unacked orphans.")
                .color(p.buy),
        );
    } else {
        for w in &report.warnings {
            let (col, fill) = match w.severity {
                WarningSeverity::Critical => (p.sell_bright, p.sell_fill),
                WarningSeverity::Warning => (p.warn, p.warn_fill),
                WarningSeverity::Info => (p.rx, p.rx_fill),
            };
            egui::Frame::NONE
                .fill(fill)
                .stroke(Stroke::new(stroke::THIN, col))
                .corner_radius(radius::MD)
                .inner_margin(space::MD)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&w.title).strong().color(col));
                    ui.label(RichText::new(&w.detail).small().color(p.text));
                });
            ui.add_space(space::SM);
        }
    }

    // 2. KPI summary strip
    ui.add_space(space::SM);
    let total_secs = report.total_test_secs();
    let total_val = total_secs.map_or_else(|| "—".into(), fmt_secs);
    let total_sub = match report.completion_secs {
        Some(secs) if (report.duration_secs - secs).abs() >= 0.05 => {
            format!("1st->last · wall {}", fmt_secs(report.duration_secs))
        }
        Some(_) => "1st sent -> last reply".into(),
        None if total_secs.is_some() => "wall time".into(),
        None => "no responses".into(),
    };
    let total_delta = total_secs
        .zip(baseline.and_then(BenchmarkReport::total_test_secs))
        .and_then(|(curr, base)| fmt_time_delta(curr, base))
        .map(|(txt, ok)| (txt, if ok { p.buy } else { p.sell_bright }));
    ui.horizontal_wrapped(|ui| {
        kpi_box_detail(
            ui,
            p,
            "Total Test Time",
            &total_val,
            Some(&total_sub),
            total_delta,
            true,
        );
        kpi_box(
            ui,
            p,
            "Sustained",
            &format!("{:.0}/s", report.sustained_orders_per_sec),
            baseline
                .map(|b| pct_delta(report.sustained_orders_per_sec, b.sustained_orders_per_sec)),
        );
        kpi_box(
            ui,
            p,
            "Peak 1s",
            &format!("{}/s", report.peak_orders_per_sec),
            None,
        );
        if let Some(dma) = &report.dma {
            for (label, q) in dma.paths() {
                let delta = baseline
                    .and_then(|b| b.dma.as_ref())
                    .and_then(|base| base.paths().into_iter().find(|(name, _)| *name == label))
                    .filter(|(_, other)| q.count >= 1 && other.count >= 1)
                    .map(|(_, other)| pct_delta_u64(q.p99_us, other.p99_us));
                kpi_box(
                    ui,
                    p,
                    &format!("{label} p99"),
                    &q.display(q.p99_us, 1),
                    delta,
                );
            }
        } else {
            kpi_box(
                ui,
                p,
                "p50 Ack",
                &fmt_us(report.ack_service.p50_us),
                baseline.map(|b| pct_delta_u64(report.ack_service.p50_us, b.ack_service.p50_us)),
            );
            kpi_box(
                ui,
                p,
                "p99 Ack",
                &fmt_us(report.ack_service.p99_us),
                baseline.map(|b| pct_delta_u64(report.ack_service.p99_us, b.ack_service.p99_us)),
            );
            kpi_box(
                ui,
                p,
                "p99.9 Ack",
                &fmt_us(report.ack_service.p99_9_us),
                None,
            );
            kpi_box(
                ui,
                p,
                "p99 Corrected",
                &fmt_us(report.ack_corrected.p99_us),
                None,
            );
        }
    });

    // 2b. Benchmark Progress across runs on the same test system
    let progress_action = draw_progress_section(ui, report, baseline, reports, p);

    // 3. SLA Checks
    if !report.sla_checks.is_empty() {
        ui.add_space(space::SM);
        ui.label(RichText::new("SLA Verification").strong().color(p.accent));
        egui::Grid::new("lt_sla_grid").striped(true).show(ui, |ui| {
            for c in &report.sla_checks {
                ui.label(&c.name);
                ui.monospace(&c.target);
                ui.monospace(&c.actual);
                let col = if c.passed { p.buy } else { p.sell_bright };
                ui.label(
                    RichText::new(if c.passed { "PASS" } else { "FAIL" })
                        .strong()
                        .color(col),
                );
                ui.end_row();
            }
        });
    }

    if !report.time_series.is_empty() {
        paint_timeseries_chart(ui, report, baseline, p);
    }

    draw_capacity_ladder(
        ui,
        &report.capacity_ladder,
        report.capacity.as_ref(),
        "lt_capacity",
        p,
    );

    if let Some(dma) = &report.dma {
        ui.strong(if dma.diagnostics.has_errors() {
            "DMA correlation incomplete"
        } else {
            "DMA correlation complete"
        });
        ui.label(dma.coverage());
        ui.small(dma.diagnostics.summary());
        ui.small("DMA excludes broker processing. All measured samples are shown (with <100 samples, p99/p99.9 may equal the slowest reply).");
        draw_quantiles(ui, p, "DMA · HdrHistogram latency", dma.paths(), true);
        paint_dma_charts(ui, report, dma, p);
        if !dma.charts.is_empty() {
            draw_quantiles(ui, p, "Broker processing", dma.broker(), true);
        }
        let mut rows = report.lifecycle();
        if let Some(q) = &dma.pending_new {
            rows.insert(0, ("New -> OMS Pending New", q));
        }
        draw_quantiles(ui, p, "End-to-end latency", rows, true);
    } else {
        draw_quantiles(
            ui,
            p,
            "HdrHistogram Latency Quantiles",
            report.lifecycle(),
            false,
        );
        paint_histogram_chart(
            ui,
            &report.ack_histogram,
            "Ack Latency Distribution (Y = Samples)",
            p,
        );
        paint_tail_chart(ui, report, p);
    }

    // 6. Per-Session Table
    ui.add_space(space::MD);
    ui.label(
        RichText::new("Per-Session Telemetry")
            .strong()
            .color(p.accent),
    );
    egui::Grid::new("lt_sess_grid")
        .striped(true)
        .spacing([space::MD, space::XS])
        .show(ui, |ui| {
            for h in [
                "Session", "Role", "TX", "RX", "Orders", "Acks", "Part", "Full", "Rej", "Backp",
                "Slip",
            ] {
                ui.label(RichText::new(h).small().color(p.muted));
            }
            ui.end_row();
            for s in &report.sessions {
                ui.label(&s.name);
                ui.monospace(&s.role);
                ui.monospace(s.tx_msgs.to_string());
                ui.monospace(s.rx_msgs.to_string());
                ui.monospace(s.orders_sent.to_string());
                ui.monospace(s.acks.to_string());
                ui.monospace(s.partial_fills.to_string());
                ui.monospace(s.full_fills.to_string());
                ui.monospace(s.rejects.to_string());
                ui.monospace(s.backpressure_events.to_string());
                ui.monospace(s.pacing_slips.to_string());
                ui.end_row();
            }
        });
    progress_action
}

#[allow(clippy::too_many_lines)]
fn draw_progress_section(
    ui: &mut egui::Ui,
    report: &BenchmarkReport,
    baseline: Option<&BenchmarkReport>,
    reports: &[BenchmarkReport],
    p: &Palette,
) -> ProgressAction {
    let mut action = ProgressAction::default();
    let sys_key = report.system_key();
    let mut series: Vec<&BenchmarkReport> = reports
        .iter()
        .filter(|r| {
            r.system_key() == sys_key && r.same_workload(report) && r.total_test_secs().is_some()
        })
        .collect();
    if series.len() < 2 {
        return action;
    }
    series.sort_by_key(|r| r.started_ms);

    let ref_run = baseline
        .filter(|b| series.iter().any(|r| r.id == b.id))
        .unwrap_or(series[0]);
    let ref_is_base = baseline.is_some_and(|b| b.id == ref_run.id);

    ui.add_space(space::SM);
    section_frame(
        ui,
        p,
        &format!(
            "Benchmark Progress · Same System and Workload ({}, {} runs)",
            report.system_label(),
            series.len()
        ),
        |ui| {
            let (head_ref, head_cur) = if ref_run.id == report.id {
                (series[0], series[series.len() - 1])
            } else {
                (ref_run, report)
            };
            ui.horizontal_wrapped(|ui| {
                if let (Some(t0), Some(t1)) =
                    (head_ref.total_test_secs(), head_cur.total_test_secs())
                {
                    ui.monospace(format!("{} -> {}", fmt_secs(t0), fmt_secs(t1)));
                    if let Some((delta, improved)) = fmt_time_delta(t1, t0) {
                        ui.label(
                            RichText::new(delta)
                                .monospace()
                                .strong()
                                .color(if improved { p.buy } else { p.sell_bright }),
                        );
                    }
                }
            });
            ui.add_space(space::SM);
            paint_progress_chart(ui, &series, report, ref_run, p);
            ui.add_space(space::SM);
            draw_progress_table(
                ui,
                &series,
                report,
                baseline,
                ref_run,
                ref_is_base,
                p,
                &mut action,
            );
        },
    );
    action
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn draw_progress_table(
    ui: &mut egui::Ui,
    series: &[&BenchmarkReport],
    current: &BenchmarkReport,
    baseline: Option<&BenchmarkReport>,
    ref_run: &BenchmarkReport,
    ref_is_base: bool,
    p: &Palette,
    action: &mut ProgressAction,
) {
    let ref_t = ref_run.total_test_secs();
    egui::ScrollArea::horizontal()
        .id_salt("lt_progress_tbl")
        .show(ui, |ui| {
            egui::Grid::new("lt_progress_grid")
                .striped(true)
                .spacing([space::MD, space::XS])
                .show(ui, |ui| {
                    let ref_hdr = if ref_is_base { "vs Base" } else { "vs First" };
                    for h in [
                        "#",
                        "Run",
                        "Orders",
                        "Total Time",
                        ref_hdr,
                        "vs Prev",
                        "Rate",
                        "p99",
                        "",
                    ] {
                        ui.label(RichText::new(h).small().color(p.muted));
                    }
                    ui.end_row();
                    for (idx, run) in series.iter().enumerate() {
                        let t = run.total_test_secs();
                        let is_cur = run.id == current.id;
                        let is_base = baseline.is_some_and(|b| b.id == run.id);
                        ui.monospace(format!("#{}", idx + 1));
                        let mut name = run.name.clone();
                        if is_cur {
                            name.push_str(" [current]");
                        } else if is_base {
                            name.push_str(" [base]");
                        }
                        let name_txt = if is_cur {
                            RichText::new(name).strong().color(p.accent)
                        } else if is_base {
                            RichText::new(name).strong().color(p.warn)
                        } else {
                            RichText::new(name)
                        };
                        ui.label(name_txt);
                        ui.monospace(run.funnel.orders_sent.to_string());
                        ui.label(
                            RichText::new(t.map_or_else(|| "—".into(), fmt_secs))
                                .monospace()
                                .strong()
                                .color(p.accent),
                        );
                        if run.id == ref_run.id {
                            ui.label(
                                RichText::new(if ref_is_base { "baseline" } else { "first" })
                                    .small()
                                    .color(p.muted),
                            );
                        } else if let Some((txt, ok)) =
                            t.zip(ref_t).and_then(|(c, b)| fmt_time_delta(c, b))
                        {
                            ui.label(RichText::new(txt).monospace().small().color(if ok {
                                p.buy
                            } else {
                                p.sell_bright
                            }));
                        } else {
                            ui.monospace("—");
                        }
                        if idx == 0 {
                            ui.monospace("—");
                        } else if let (Some(curr), Some(prev)) =
                            (t, series[idx - 1].total_test_secs())
                        {
                            let diff = curr - prev;
                            let sign = if diff >= 0.0 { "+" } else { "-" };
                            ui.label(
                                RichText::new(format!("{sign}{}", fmt_secs(diff.abs())))
                                    .monospace()
                                    .small()
                                    .color(if diff <= 0.0 { p.buy } else { p.sell_bright }),
                            );
                        } else {
                            ui.monospace("—");
                        }
                        ui.monospace(format!("{:.0}/s", run.sustained_orders_per_sec));
                        let p99_us = run.dma.as_ref().map_or(run.ack_service.p99_us, |d| {
                            if d.combined_ack.count > 0 {
                                d.combined_ack.p99_us
                            } else {
                                d.order_forward.p99_us
                            }
                        });
                        ui.monospace(if p99_us > 0 {
                            fmt_us(p99_us)
                        } else {
                            "—".into()
                        });
                        ui.horizontal(|ui| {
                            if !is_cur {
                                if ui.small_button("View").clicked() {
                                    action.select_id = Some(run.id.clone());
                                }
                                let lbl = if is_base { "Clear" } else { "Base" };
                                if ui.small_button(lbl).clicked() {
                                    action.toggle_base_id = Some(run.id.clone());
                                }
                            }
                        });
                        ui.end_row();
                    }
                });
        });
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::too_many_lines
)]
fn paint_progress_chart(
    ui: &mut egui::Ui,
    series: &[&BenchmarkReport],
    current: &BenchmarkReport,
    ref_run: &BenchmarkReport,
    p: &Palette,
) {
    let desired = Vec2::new(ui.available_width().max(field::XL), panel::SM);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, radius::MD, p.surface);
    painter.rect_stroke(
        rect,
        radius::MD,
        Stroke::new(stroke::THIN, p.border),
        egui::StrokeKind::Inside,
    );
    let max_t = series
        .iter()
        .filter_map(|r| r.total_test_secs())
        .fold(0.0001_f64, f64::max) as f32;
    let plot = Rect::from_min_max(
        rect.left_top() + Vec2::new(field::XS, space::XL),
        rect.right_bottom() - Vec2::new(space::LG, space::XL),
    );
    let (axis_max, unit) = if max_t < 1.0 {
        (max_t * 1000.0, "ms")
    } else {
        (max_t, "s")
    };
    paint_y_axis(painter, plot, axis_max, unit, p.muted, false);
    if let Some(ref_t) = ref_run.total_test_secs() {
        let ry = plot.bottom() - (ref_t as f32 / max_t) * plot.height();
        painter.hline(plot.x_range(), ry, Stroke::new(stroke::THIN, p.warn));
    }
    let slot = plot.width() / series.len().max(1) as f32;
    let bar_w = (slot * 0.58).clamp(8.0, 38.0);
    let mut trend_pts = Vec::with_capacity(series.len());
    for (idx, run) in series.iter().enumerate() {
        let t = run.total_test_secs().unwrap_or(0.0) as f32;
        let cx = plot.left() + slot * (idx as f32 + 0.5);
        let h = ((t / max_t) * plot.height()).max(2.0);
        let y0 = plot.bottom() - h;
        let is_cur = run.id == current.id;
        let is_ref = run.id == ref_run.id;
        let fill = if is_cur {
            p.accent
        } else if is_ref {
            p.warn
        } else {
            p.rx
        };
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(cx - bar_w * 0.5, y0),
                Pos2::new(cx + bar_w * 0.5, plot.bottom()),
            ),
            radius::SM,
            fill,
        );
        if series.len() <= 10 || is_cur || is_ref {
            painter.text(
                Pos2::new(cx, (y0 - space::MD).max(rect.top() + space::MD)),
                egui::Align2::CENTER_CENTER,
                fmt_secs(f64::from(t)),
                egui::FontId::monospace(font::CAPTION),
                if is_cur { p.accent } else { p.text },
            );
        }
        painter.text(
            Pos2::new(cx, rect.bottom() - space::XL * 0.5),
            egui::Align2::CENTER_CENTER,
            format!("#{}", idx + 1),
            egui::FontId::monospace(font::CAPTION),
            if is_cur { p.accent } else { p.muted },
        );
        trend_pts.push(Pos2::new(cx, y0));
    }
    if trend_pts.len() >= 2 {
        painter.add(egui::Shape::line(
            trend_pts,
            Stroke::new(stroke::THICK, p.accent),
        ));
    }
}

fn draw_capacity_ladder(
    ui: &mut egui::Ui,
    steps: &[StepSummary],
    capacity: Option<&Capacity>,
    id: &str,
    p: &Palette,
) {
    if steps.is_empty() {
        return;
    }
    ui.add_space(space::SM);
    ui.label(RichText::new("Capacity Ladder").strong().color(p.accent));
    if let Some(cap) = capacity {
        ui.label(RichText::new(&cap.summary).color(if cap.limit_found { p.warn } else { p.text }));
    }
    let (head, rows) = fixtester_desktop::load::capacity::table(steps);
    egui::ScrollArea::horizontal()
        .id_salt((id, "scroll"))
        .show(ui, |ui| {
            egui::Grid::new((id, "grid")).striped(true).show(ui, |ui| {
                for h in &head {
                    ui.strong(*h);
                }
                ui.end_row();
                for row in rows {
                    for (h, cell) in head.iter().zip(row) {
                        match (*h, cell.as_str()) {
                            ("Verdict", "PASS") => {
                                ui.label(RichText::new(cell).strong().color(p.buy))
                            }
                            ("Verdict", "FAIL" | "GENERATOR") => {
                                ui.label(RichText::new(cell).strong().color(p.sell_bright))
                            }
                            _ => ui.monospace(cell),
                        };
                    }
                    ui.end_row();
                }
            });
        });
}

fn draw_quantiles<'a>(
    ui: &mut egui::Ui,
    p: &Palette,
    title: &str,
    rows: impl IntoIterator<Item = (&'a str, &'a Quantiles)>,
    _dma: bool,
) {
    ui.add_space(space::SM);
    ui.label(RichText::new(title).strong().color(p.accent));
    egui::ScrollArea::horizontal()
        .id_salt(title)
        .show(ui, |ui| {
            egui::Grid::new(("lt_q_grid", title))
                .striped(true)
                .spacing([space::MD, space::XS])
                .show(ui, |ui| {
                    for hdr in [
                        "Hop", "Count", "Min", "Mean", "p50", "p90", "p95", "p99", "p99.9",
                        "p99.99", "Max",
                    ] {
                        ui.label(RichText::new(hdr).small().color(p.muted));
                    }
                    ui.end_row();
                    for (label, q) in rows {
                        ui.label(label);
                        ui.monospace(q.count.to_string());
                        ui.monospace(q.display(q.min_us, 1));
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        ui.monospace(q.display(q.mean_us.round() as u64, 1));
                        for (us, n) in q.tail() {
                            let text = RichText::new(q.display(us, 1)).monospace();
                            ui.label(if n == 100 {
                                text.strong().color(p.accent)
                            } else {
                                text
                            });
                        }
                        ui.end_row();
                    }
                });
        });
}

#[allow(clippy::cast_precision_loss)]
fn paint_dma_charts(ui: &mut egui::Ui, report: &BenchmarkReport, dma: &DmaReport, p: &Palette) {
    let colors = p.series;
    ui.horizontal_wrapped(|ui| {
        for ((name, q), color) in dma.paths().into_iter().zip(colors) {
            if q.count > 0 {
                ui.colored_label(color, name);
            }
        }
    });
    for plot in dma.plots(report) {
        if plot.series.iter().all(Vec::is_empty) {
            continue;
        }
        ui.strong(plot.title);
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width().max(field::XL), panel::SM),
            egui::Sense::hover(),
        );
        let painter = ui.painter();
        painter.rect_filled(rect, radius::MD, p.surface_recessed);
        let bounds = Rect::from_min_max(
            rect.left_top() + Vec2::new(field::XS, space::XL),
            rect.right_bottom() - Vec2::new(space::XXL, space::XL),
        );
        paint_y_axis(painter, bounds, plot.max_y as f32, "µs", p.muted, false);
        let x = |i| bounds.left() + bounds.width() * i as f32 / plot.max_x as f32;
        for (i, label) in plot.labels {
            painter.text(
                Pos2::new(x(i), rect.bottom() - space::XL * 0.5),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::monospace(font::CAPTION),
                p.muted,
            );
        }
        for (series, color) in plot.series.iter().zip(colors) {
            let mut prev = None;
            for &(i, us) in series {
                let pos = Pos2::new(
                    x(i),
                    bounds.bottom() - bounds.height() * us as f32 / plot.max_y as f32,
                );
                painter.circle_filled(pos, radius::SM, color);
                if !plot.scatter
                    && let Some(start) = prev
                {
                    painter.line_segment([start, pos], Stroke::new(stroke::THICK, color));
                }
                prev = Some(pos);
            }
        }
    }
    for chart in &dma.charts {
        if !chart.histogram.is_empty() {
            ui.collapsing(format!("{} · latency distribution", chart.name), |ui| {
                paint_histogram_chart(ui, &chart.histogram, "Samples by latency", p);
            });
        }
    }
}

fn kpi_box(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str, delta: Option<String>) {
    kpi_box_detail(
        ui,
        p,
        label,
        value,
        None,
        delta.map(|d| (d, p.muted)),
        false,
    );
}

fn kpi_box_detail(
    ui: &mut egui::Ui,
    p: &Palette,
    label: &str,
    value: &str,
    subtitle: Option<&str>,
    delta: Option<(String, Color32)>,
    primary: bool,
) {
    let stroke = if primary {
        Stroke::new(stroke::THICK, p.accent)
    } else {
        Stroke::new(stroke::THIN, p.border)
    };
    egui::Frame::NONE
        .fill(p.surface)
        .stroke(stroke)
        .corner_radius(radius::MD)
        .inner_margin(egui::vec2(space::LG, space::MD))
        .show(ui, |ui| {
            ui.label(RichText::new(label).small().color(p.muted));
            ui.label(
                RichText::new(value)
                    .monospace()
                    .strong()
                    .size(font::TITLE)
                    .color(p.accent),
            );
            if let Some(sub) = subtitle {
                ui.label(RichText::new(sub).small().color(p.muted));
            }
            if let Some((d, col)) = delta {
                ui.label(RichText::new(d).monospace().small().color(col));
            }
        });
}

fn pct_delta(curr: f64, base: f64) -> String {
    if base.abs() < f64::EPSILON {
        return String::new();
    }
    let pct = ((curr - base) / base) * 100.0;
    format!("{pct:+.1}% vs base")
}

#[allow(clippy::cast_precision_loss)]
fn pct_delta_u64(curr: u64, base: u64) -> String {
    pct_delta(curr as f64, base as f64)
}

fn paint_y_axis(
    painter: &egui::Painter,
    plot: Rect,
    maximum: f32,
    unit: &str,
    color: Color32,
    right: bool,
) {
    let (x, dx, align) = if right {
        (plot.right(), space::SM, egui::Align2::LEFT_CENTER)
    } else {
        (plot.left(), -space::SM, egui::Align2::RIGHT_CENTER)
    };
    let stroke = Stroke::new(stroke::THIN, color);
    painter.vline(x, plot.y_range(), stroke);
    for fraction in [0.0, 0.5, 1.0] {
        let value = maximum * fraction;
        if unit == "Samples" && value.fract() != 0.0 {
            continue;
        }
        let y = plot.bottom() - fraction * plot.height();
        painter.line_segment([Pos2::new(x, y), Pos2::new(x + dx, y)], stroke);
        let label = if value >= 1_000_000.0 {
            format!("{value:.1e}")
        } else {
            value.to_string()
        };
        painter.text(
            Pos2::new(x + dx * 1.5, y),
            align,
            label,
            egui::FontId::monospace(font::CAPTION),
            color,
        );
    }
}

#[allow(clippy::cast_precision_loss)]
fn paint_histogram_chart(ui: &mut egui::Ui, buckets: &[HistogramBucket], title: &str, p: &Palette) {
    ui.label(RichText::new(title).strong().small().color(p.accent));
    let desired = Vec2::new(ui.available_width().max(field::XL), panel::SM);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, radius::MD, p.surface_recessed);
    painter.rect_stroke(
        rect,
        radius::MD,
        Stroke::new(stroke::THIN, p.border),
        egui::StrokeKind::Inside,
    );
    let max_c = buckets.iter().map(|b| b.count).max().unwrap_or(1).max(1) as f32;
    let count = buckets.len().max(1) as f32;
    let pad = field::XS;
    let plot = Rect::from_min_max(
        rect.left_top() + Vec2::new(pad, space::XL),
        rect.right_bottom() - Vec2::new(space::MD, space::XL),
    );
    paint_y_axis(painter, plot, max_c, "Samples", p.muted, false);
    let bar_w = plot.width() / count;
    for (idx, bucket) in buckets.iter().enumerate() {
        let h = (bucket.count as f32 / max_c) * plot.height();
        let x0 = rect.left() + pad + idx as f32 * bar_w + 2.0;
        let x1 = (x0 + bar_w - 4.0).max(x0 + 2.0);
        let y1 = rect.bottom() - space::XL;
        let y0 = y1 - h;
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1)),
            radius::SM,
            p.accent,
        );
        painter.text(
            Pos2::new(f32::midpoint(x0, x1), rect.bottom() - space::XL * 0.5),
            egui::Align2::CENTER_CENTER,
            &bucket.label,
            egui::FontId::monospace(font::CAPTION),
            p.muted,
        );
    }
}

#[allow(clippy::cast_precision_loss)]
fn paint_tail_chart(ui: &mut egui::Ui, report: &BenchmarkReport, p: &Palette) {
    ui.label(
        RichText::new(
            "Gil Tene Tail Latency Curve (µs, Green = Service, Amber = Open-Loop Corrected)",
        )
        .strong()
        .small()
        .color(p.accent),
    );
    let desired = Vec2::new(ui.available_width().max(field::XL), panel::SM);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, radius::MD, p.surface_recessed);
    painter.rect_stroke(
        rect,
        radius::MD,
        Stroke::new(stroke::THIN, p.border),
        egui::StrokeKind::Inside,
    );
    if report.tail_curve.len() < 2 {
        return;
    }
    let max_v_u64 = report
        .tail_curve
        .iter()
        .map(|pt| pt.service_us.max(pt.corrected_us))
        .max()
        .unwrap_or(1)
        .max(1);
    let max_v = max_v_u64 as f32;
    let plot = Rect::from_min_max(
        rect.left_top() + Vec2::new(field::XS, space::XL),
        rect.right_bottom() - Vec2::new(space::XL, space::XL),
    );
    paint_y_axis(painter, plot, max_v, "µs", p.muted, false);
    let n = (report.tail_curve.len() - 1) as f32;
    let mut svc_pts = Vec::with_capacity(report.tail_curve.len());
    let mut cor_pts = Vec::with_capacity(report.tail_curve.len());
    for (idx, pt) in report.tail_curve.iter().enumerate() {
        let x = plot.left() + (idx as f32 / n) * plot.width();
        let y_s = plot.bottom() - (pt.service_us as f32 / max_v) * plot.height();
        let y_c = plot.bottom() - (pt.corrected_us as f32 / max_v) * plot.height();
        svc_pts.push(Pos2::new(x, y_s));
        cor_pts.push(Pos2::new(x, y_c));
        painter.text(
            Pos2::new(x, rect.bottom() - space::XL * 0.5),
            egui::Align2::CENTER_CENTER,
            &pt.label,
            egui::FontId::monospace(font::CAPTION),
            p.muted,
        );
    }
    painter.add(egui::Shape::line(
        cor_pts,
        Stroke::new(stroke::THICK, p.warn),
    ));
    painter.add(egui::Shape::line(
        svc_pts,
        Stroke::new(stroke::THICK, p.accent),
    ));
    painter.text(
        Pos2::new(rect.right() - space::MD, rect.top() + space::XL * 0.5),
        egui::Align2::RIGHT_CENTER,
        format!("max {}", fmt_us(max_v_u64)),
        egui::FontId::monospace(font::CAPTION),
        p.muted,
    );
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
fn paint_timeseries_chart(
    ui: &mut egui::Ui,
    report: &BenchmarkReport,
    baseline: Option<&BenchmarkReport>,
    p: &Palette,
) {
    let runs = [(report, p.rx), (baseline.unwrap_or(report), p.buy)];
    let runs = &runs[..if baseline.is_some() { 2 } else { 1 }];
    let full = runs
        .iter()
        .filter_map(|(r, _)| r.time_series.last().map(|b| b.second + 1))
        .max()
        .unwrap_or(1);
    let id = ui.make_persistent_id(("ack-range", &report.id, baseline.map(|r| &r.id)));
    let (lo, hi) = ui
        .data(|d| d.get_temp::<(u64, u64)>(id))
        .unwrap_or((0, full));
    ui.horizontal_wrapped(|ui| {
        ui.strong("Ack p99");
        ui.colored_label(p.rx, "Current");
        if baseline.is_some() {
            ui.colored_label(p.buy, "Baseline");
        }
        ui.small(format!("{lo}–{hi} s · Drag to zoom"));
        if (lo, hi) != (0, full) && ui.button("Reset zoom").clicked() {
            ui.data_mut(|d| d.remove::<(u64, u64)>(id));
        }
    });
    let desired = Vec2::new(ui.available_width().max(field::XL), panel::SM);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
    let painter = ui.painter();
    painter.rect_filled(rect, radius::MD, p.surface_recessed);
    let plot = rect.shrink2(Vec2::new(field::XS, space::XL));
    let range = |t: u64| t >= lo && t < hi;
    let max = runs
        .iter()
        .flat_map(|(r, _)| &r.time_series)
        .filter(|b| range(b.second))
        .map(|b| b.p99_us)
        .max()
        .unwrap_or(1)
        .max(1);
    let (scale, unit) = match max {
        1_000_000..=u64::MAX => (1_000_000.0, "s"),
        1000..=999_999 => (1000.0, "ms"),
        _ => (1.0, "µs"),
    };
    paint_y_axis(painter, plot, max as f32 / scale, unit, p.muted, false);
    let x = |t: u64| plot.left() + ((t - lo) as f32 + 0.5) / (hi - lo) as f32 * plot.width();
    let y = |v: u64| plot.bottom() - v as f32 / max as f32 * plot.height();
    let second = |pos: Pos2| {
        lo + (((pos.x - plot.left()) / plot.width() * (hi - lo) as f32) as u64).min(hi - lo - 1)
    };
    let cursor = response
        .hover_pos()
        .or_else(|| response.interact_pointer_pos());
    let at = cursor.map(second);
    let nearest = cursor.and_then(|pos| {
        runs.iter()
            .enumerate()
            .filter_map(|(i, (r, _))| {
                let row = r
                    .time_series
                    .binary_search_by_key(&second(pos), |b| b.second)
                    .ok()?;
                let v = r.time_series[row].p99_us;
                (v > 0).then_some((i, (y(v) - pos.y).abs()))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|v| v.0)
    });
    for (i, (run, color)) in runs
        .iter()
        .enumerate()
        .filter(|(i, _)| nearest != Some(*i))
        .chain(runs.iter().enumerate().filter(|(i, _)| nearest == Some(*i)))
    {
        let line = match nearest {
            Some(j) if i == j => Stroke::new(stroke::THICK + stroke::THIN, *color),
            Some(_) => Stroke::new(stroke::THIN, color.gamma_multiply(0.4)),
            None => Stroke::new(stroke::THICK, *color),
        };
        let mut prev = None;
        for b in run
            .time_series
            .iter()
            .filter(|b| range(b.second) && b.p99_us > 0)
        {
            let point = Pos2::new(x(b.second), y(b.p99_us));
            if let Some((t, last)) = prev
                && t + 1 == b.second
            {
                painter.line_segment([last, point], line);
            } else {
                painter.circle_filled(point, radius::SM, line.color);
            }
            if at == Some(b.second) {
                painter.circle_filled(point, radius::MD, line.color);
            }
            prev = Some((b.second, point));
        }
    }
    if let Some(t) = at {
        painter.vline(x(t), plot.y_range(), Stroke::new(stroke::THIN, p.muted));
        let anchor = id.with("drag");
        if response.drag_started()
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        {
            ui.data_mut(|d| d.insert_temp(anchor, second(origin)));
        }
        if let Some(start) = ui.data(|d| d.get_temp::<u64>(anchor))
            && range(start)
        {
            if response.dragged() {
                painter.rect_filled(
                    Rect::from_two_pos(
                        Pos2::new(x(start), plot.top()),
                        Pos2::new(x(t), plot.bottom()),
                    ),
                    radius::SM,
                    p.rx.gamma_multiply(0.16),
                );
            }
            if response.drag_stopped() && start != t {
                ui.data_mut(|d| d.insert_temp(id, (start.min(t), start.max(t) + 1)));
            }
        }
        response.on_hover_ui(|ui| {
            for (r, color) in runs {
                let Some(row) = r.time_series.iter().find(|b| b.second == t) else {
                    continue;
                };
                let mut buf = [0; 21];
                let time = r.series_origin_ms.map_or_else(
                    || format!("+{t} s"),
                    |ms| {
                        let stamp = fix_codec::write_utc_timestamp(
                            fix_codec::UtcMillis(ms + t * 1000),
                            &mut buf,
                        );
                        format!("{} UTC", String::from_utf8_lossy(stamp))
                    },
                );
                ui.colored_label(*color, format!("{} · {time}", r.name));
                let value = if row.p99_us == 0 {
                    "—".into()
                } else {
                    format!("{:.2} {unit}", row.p99_us as f32 / scale)
                };
                ui.label(format!(
                    "p99 {value} · {} sent · {} timed · {} rejects · {} open",
                    row.tx_orders, row.timed_acks, row.rx_rejects, row.inflight
                ));
            }
        });
    }
    if report.has_intervals() {
        ui.small("Use Explore charts for linked order rates, distributions and exports.");
    } else {
        ui.small("No interval histograms. Legacy runs show the highest initiator p99 per second.");
    }
}
