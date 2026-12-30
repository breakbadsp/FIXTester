//! The OMS Negative & Fuzz Suite panel and results view in FIX Conformance.

use super::Workspace;
use super::kit::{self, ButtonKind, Tone};
use super::theme::Palette;
use egui::{ComboBox, RichText, ScrollArea, Stroke, Ui};
use fix_session::Role;
use fixtester_desktop::counterparty::fuzz::{
    Category, Config, FuzzStrategy, Outcome, Preset, Preview,
};
use fixtester_desktop::counterparty::session_faults::{Secret, Side};
use fixtester_desktop::counterparty::{Command, Lab};
use fixtester_desktop::design::{radius, space, stroke};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum OutcomeFilter {
    #[default]
    All,
    Fail,
    Warning,
    Pass,
    Skipped,
}

impl OutcomeFilter {
    fn matches(self, outcome: Outcome) -> bool {
        match self {
            Self::All => true,
            Self::Fail => outcome == Outcome::Fail,
            Self::Warning => outcome == Outcome::Warning,
            Self::Pass => outcome == Outcome::Pass,
            Self::Skipped => outcome == Outcome::Skipped,
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
pub(super) struct Form {
    pub(super) open: bool,
    preset: Preset,
    categories: BTreeSet<Category>,
    strategies: BTreeSet<FuzzStrategy>,
    allow_disruptive: bool,
    msg_types: String,
    random_count: usize,
    seed: String,
    replay_case: String,
    custom_tags: String,
    custom_values: String,
    symbol: String,
    account: String,
    probe_every: usize,
    pace_ms: u64,
    reply_ms: u64,
    connect_ms: u64,
    first_seq: u64,
    canary_order: bool,
    stop_on_fail: bool,
    username: String,
    password: String,
    filter: OutcomeFilter,
    search: String,
    /// The approved settings and their preview.
    preview: Option<(Config, Preview)>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            open: false,
            preset: Preset::QuickSmoke,
            categories: Category::ALL.into_iter().collect(),
            strategies: FuzzStrategy::ALL.into_iter().collect(),
            allow_disruptive: true,
            msg_types: String::new(),
            random_count: 25,
            seed: String::new(),
            replay_case: String::new(),
            custom_tags: String::new(),
            custom_values: String::new(),
            symbol: "AAPL".into(),
            account: String::new(),
            probe_every: 10,
            pace_ms: 20,
            reply_ms: 3_000,
            connect_ms: 30_000,
            first_seq: 1,
            canary_order: true,
            stop_on_fail: true,
            username: String::new(),
            password: String::new(),
            filter: OutcomeFilter::All,
            search: String::new(),
            preview: None,
        }
    }
}

impl Form {
    fn apply_preset(&mut self, preset: Preset) {
        self.preset = preset;
        match preset {
            Preset::QuickSmoke => {
                self.allow_disruptive = false;
                self.random_count = 20;
                self.categories = [
                    Category::FieldTypes,
                    Category::RequiredDuplicate,
                    Category::RepeatingGroups,
                    Category::SemanticState,
                    Category::RandomFuzz,
                ]
                .into_iter()
                .collect();
            }
            Preset::FullMatrix => {
                self.allow_disruptive = true;
                self.random_count = 50;
                self.categories = [
                    Category::SessionHeader,
                    Category::FieldTypes,
                    Category::RequiredDuplicate,
                    Category::RepeatingGroups,
                    Category::SemanticState,
                    Category::RandomFuzz,
                ]
                .into_iter()
                .collect();
            }
            Preset::AggressiveFuzz => {
                self.allow_disruptive = true;
                self.random_count = 150;
                self.categories = Category::ALL.into_iter().collect();
                self.strategies = FuzzStrategy::ALL.into_iter().collect();
            }
            Preset::Custom => {}
        }
    }

    fn config(&self, profile: i64, side: Side) -> Config {
        let client = side == Side::Client;
        let seed = self.seed.trim().parse::<u64>().ok().filter(|s| *s != 0);
        let replay_case = self
            .replay_case
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0);
        Config {
            profile,
            preset: self.preset,
            categories: self.categories.iter().copied().collect(),
            allow_disruptive: self.allow_disruptive,
            msg_types: self.msg_types.clone(),
            random_count: self.random_count,
            strategies: self.strategies.iter().copied().collect(),
            seed,
            replay_case,
            custom_tags: self.custom_tags.clone(),
            custom_values: self.custom_values.clone(),
            symbol: self.symbol.clone(),
            account: self.account.clone(),
            probe_every: self.probe_every,
            pace_ms: self.pace_ms,
            reply_ms: self.reply_ms,
            connect_ms: self.connect_ms,
            first_seq: self.first_seq,
            canary_order: client && self.canary_order,
            stop_on_fail: self.stop_on_fail,
            username: if client {
                self.username.clone()
            } else {
                String::new()
            },
            password: Secret(if client {
                self.password.clone()
            } else {
                String::new()
            }),
            target: String::new(),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_preset_and_categories(&mut self, ui: &mut Ui) {
        let mut chosen = self.preset;
        ComboBox::from_id_salt("fuzz_preset")
            .selected_text(chosen.title())
            .show_ui(ui, |ui| {
                for preset in Preset::ALL {
                    ui.selectable_value(&mut chosen, preset, preset.title());
                }
            });
        if chosen != self.preset {
            self.apply_preset(chosen);
        }

        ui.checkbox(
            &mut self.allow_disruptive,
            "Allow disruptive wire/session garbage",
        )
        .on_hover_text(
            "Allows raw non-FIX bytes, bad BodyLength/CheckSum, truncations, and bad session headers that may drop TCP.",
        );

        let show_custom = self.preset == Preset::Custom;
        egui::CollapsingHeader::new("Categories & random fuzzer")
            .id_salt("fuzz_cats")
            .default_open(show_custom)
            .show(ui, |ui| {
                for cat in Category::ALL {
                    let mut on = self.categories.contains(&cat);
                    let suffix = if cat.disruptive() {
                        " (disruptive)"
                    } else {
                        ""
                    };
                    if ui
                        .checkbox(&mut on, format!("{}{suffix}", cat.title()))
                        .on_hover_text(cat.summary())
                        .changed()
                    {
                        self.preset = Preset::Custom;
                        if on {
                            self.categories.insert(cat);
                        } else {
                            self.categories.remove(&cat);
                        }
                    }
                }
                ui.add(
                    egui::DragValue::new(&mut self.random_count)
                        .range(0..=1_000)
                        .prefix("Random cases "),
                );
                ui.horizontal(|ui| {
                    ui.label("Seed");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.seed).hint_text("Auto (reproducible)"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Replay #");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.replay_case)
                            .hint_text("All cases (or 1..N)"),
                    );
                });
                ui.small("Random strategies");
                for st in FuzzStrategy::ALL {
                    let mut on = self.strategies.contains(&st);
                    if ui.checkbox(&mut on, st.title()).changed() {
                        if on {
                            self.strategies.insert(st);
                        } else {
                            self.strategies.remove(&st);
                        }
                    }
                }
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_advanced(&mut self, ui: &mut Ui, side: Side) {
        egui::CollapsingHeader::new("Custom tags, values & timing")
            .id_salt("fuzz_advanced")
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.msg_types)
                        .hint_text("MsgTypes filter, e.g. D,G,F (blank = all)"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_tags)
                        .hint_text("Custom tags to fuzz, e.g. 9001, 5002"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_values)
                        .hint_text("Custom hostile values, e.g. BAD_ACCT, ???"),
                );
                ui.horizontal(|ui| {
                    ui.label("Symbol");
                    ui.text_edit_singleline(&mut self.symbol);
                });
                ui.horizontal(|ui| {
                    ui.label("Account");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.account).hint_text("Optional tag 1"),
                    );
                });
                ui.add(
                    egui::DragValue::new(&mut self.probe_every)
                        .range(1..=500)
                        .prefix("Probe every ")
                        .suffix(" cases"),
                )
                .on_hover_text("Send TestRequest/Heartbeat liveness probe every N cases (1 = pinpoint exact crasher).");
                ui.add(
                    egui::DragValue::new(&mut self.pace_ms)
                        .range(0..=5_000)
                        .prefix("Pace ")
                        .suffix(" ms"),
                );
                ui.add(
                    egui::DragValue::new(&mut self.reply_ms)
                        .range(100..=60_000)
                        .prefix("Deadline ")
                        .suffix(" ms"),
                );
                if side == Side::Venue {
                    ui.add(
                        egui::DragValue::new(&mut self.connect_ms)
                            .range(1_000..=600_000)
                            .prefix("Reconnect wait ")
                            .suffix(" ms"),
                    );
                }
                ui.add(
                    egui::DragValue::new(&mut self.first_seq)
                        .range(1..=1_000_000_000)
                        .prefix("First MsgSeqNum "),
                );
                if side == Side::Client {
                    ui.checkbox(&mut self.canary_order, "Final Canary valid order")
                        .on_hover_text("Sends one clean 35=D at the end to prove the OMS still accepts valid orders.");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.username)
                            .hint_text("Username (553), if needed"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(true)
                            .hint_text("Password (554), if needed"),
                    );
                }
                ui.checkbox(&mut self.stop_on_fail, "Stop on first OMS failure");
            });
    }
}

impl Workspace {
    #[allow(clippy::too_many_lines)]
    pub(super) fn fuzz_panel(&mut self, ui: &mut Ui) {
        ui.toggle_value(
            &mut self.tests.fuzz.open,
            "Negative & fuzz (OMS) · sends FIX",
        );
        let Some((id, role)) = self.selected().map(|p| (p.id, p.profile.role)) else {
            return;
        };
        if !self.tests.fuzz.open {
            return;
        }
        let side = match role {
            Role::Initiator => Side::Client,
            Role::Acceptor => Side::Venue,
        };
        ui.small(match side {
            Side::Client => {
                "Client side: sends garbage frames, bad tags, group corruption, and seeded random FIX to the OMS. Verifies survival via liveness probes."
            }
            Side::Venue => {
                "Venue side: sends hostile ExecutionReports/CancelRejects, wire garbage, and seeded random FIX to the OMS outbound session."
            }
        });
        let form = &mut self.tests.fuzz;
        form.render_preset_and_categories(ui);
        form.render_advanced(ui, side);

        let config = form.config(id, side);
        if form.preview.as_ref().is_some_and(|(old, _)| *old != config) {
            form.preview = None;
        }
        if ui.button("Preview negative & fuzz").clicked() {
            match self.store.preview_fuzz(&config) {
                Ok(preview) => {
                    self.tests.notice.clear();
                    self.tests.fuzz.preview = Some((config, preview));
                }
                Err(e) => self.tests.notice = e.to_string(),
            }
        }
        let pal = self.palette();
        let Some((config, preview)) = self.tests.fuzz.preview.clone() else {
            return;
        };
        if preview.disruptive_cases > 0 {
            ui.colored_label(
                pal.warn,
                format!(
                    "Disruptive · {} wire/session fault cases · dedicated test session only",
                    preview.disruptive_cases
                ),
            );
        }
        ui.label(&preview.target);
        ui.small(format!(
            "{} total cases · Seed {}",
            preview.total_cases, preview.seed
        ));
        for (name, count) in &preview.category_counts {
            ui.small(format!("  {name}: {count}"));
        }
        egui::CollapsingHeader::new("Sample payloads")
            .id_salt("fuzz_samples")
            .show(ui, |ui| {
                for sample in &preview.sample_cases {
                    ui.small(format!(
                        "#{} [{}] {}",
                        sample.index, sample.msg_type, sample.title
                    ));
                    ui.add(egui::Label::new(RichText::new(&sample.sample).monospace()).wrap());
                }
            });
        if ui
            .add(kit::button(
                &pal,
                ButtonKind::Destructive,
                "Run negative & fuzz",
            ))
            .clicked()
        {
            let command = Command::Fuzz(Config {
                seed: Some(preview.seed),
                target: preview.target,
                ..config
            });
            self.tests.fuzz.preview = None;
            self.test_command(command);
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn results(ui: &mut Ui, lab: &Lab, form: &mut Form, pal: &Palette) {
    let Some(report) = lab.fuzz() else {
        return;
    };
    let (tone, headline) = if report.health.oms_survived {
        (Tone::Positive, "OMS SURVIVED")
    } else {
        (Tone::Negative, "OMS BROKE — FAILURE DETECTED")
    };
    let (fg, fill, border) = kit::colors(tone, pal);
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(stroke::THIN, border))
        .corner_radius(radius::MD)
        .inner_margin(space::MD)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(headline).strong().color(fg));
                ui.label(format!(
                    "{} ({}) · Seed {}",
                    report.profile, report.version, report.seed
                ));
                if ui.small_button("Use seed").clicked() {
                    form.seed = report.seed.to_string();
                    form.open = true;
                }
            });
            ui.small(format!(
                "{} · Probes {}/{} · Reconnects {} · Canary: {}",
                report.summary(),
                report.health.probes_passed,
                report.health.probes_run,
                report.health.reconnects,
                report.health.canary_status
            ));
        });

    ui.horizontal_wrapped(|ui| {
        for (choice, label) in [
            (
                OutcomeFilter::All,
                format!("All ({})", report.results.len()),
            ),
            (
                OutcomeFilter::Fail,
                format!("Fail ({})", report.count(Outcome::Fail)),
            ),
            (
                OutcomeFilter::Warning,
                format!("Warn ({})", report.count(Outcome::Warning)),
            ),
            (
                OutcomeFilter::Pass,
                format!("Pass ({})", report.count(Outcome::Pass)),
            ),
            (
                OutcomeFilter::Skipped,
                format!("Skip ({})", report.count(Outcome::Skipped)),
            ),
        ] {
            ui.selectable_value(&mut form.filter, choice, label);
        }
    });
    ui.add(
        egui::TextEdit::singleline(&mut form.search)
            .hint_text("Filter cases by title, category, MsgType, or wire bytes")
            .desired_width(ui.available_width()),
    );
    let q = form.search.to_lowercase();
    let max_h = ui.available_height() / 2.0;
    ScrollArea::vertical()
        .id_salt("fuzz_results")
        .max_height(max_h)
        .show(ui, |ui| {
            for r in &report.results {
                if !form.filter.matches(r.outcome) {
                    continue;
                }
                if !q.is_empty()
                    && !r.title.to_lowercase().contains(&q)
                    && !r.detail.to_lowercase().contains(&q)
                    && !r.msg_type.to_lowercase().contains(&q)
                    && !r.reaction.to_lowercase().contains(&q)
                    && !r.wire_sent.to_lowercase().contains(&q)
                {
                    continue;
                }
                render_case_row(ui, r, report.seed, form, pal);
            }
        });
    ui.separator();
}

fn render_case_row(
    ui: &mut Ui,
    r: &fixtester_desktop::counterparty::fuzz::CaseResult,
    seed: u64,
    form: &mut Form,
    pal: &Palette,
) {
    let color = match r.outcome {
        Outcome::Pass => kit::colors(Tone::Positive, pal).0,
        Outcome::Warning => pal.warn,
        Outcome::Fail => pal.sell_bright,
        Outcome::Skipped => pal.muted,
    };
    let title = format!(
        "#{} {:?} · [{}] {}",
        r.index, r.outcome, r.msg_type, r.title
    );
    egui::CollapsingHeader::new(RichText::new(title).color(color))
        .id_salt(("fuzz_case", r.index, &r.id))
        .show(ui, |ui| {
            ui.small(format!("Category: {} · {}", r.category.title(), r.detail));
            if !r.reaction.is_empty() {
                ui.label(format!("Reaction: {}", r.reaction));
            }
            ui.label(&r.reason);
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Copy wire bytes").clicked() {
                    ui.ctx().copy_text(r.wire_sent.clone());
                }
                if ui.small_button("Replay this case").clicked() {
                    form.seed = seed.to_string();
                    form.replay_case = r.index.to_string();
                    form.open = true;
                    form.preview = None;
                }
            });
            for line in &r.transcript {
                let arrow = if line.sent { "->" } else { "<-" };
                let text = format!("{:>5} ms {arrow} {}", line.ms, line.raw);
                ui.add(egui::Label::new(RichText::new(text).monospace()).wrap());
            }
        });
}
