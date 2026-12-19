use std::io::{Read, Write};

use super::{Workspace, WorkspaceView};
use egui::{ComboBox, RichText, ScrollArea, Ui};
use fix_session::Role;
use fixreagent::{Mode, Outcome, Scenario, Version};
use fixtester_desktop::{
    Result,
    counterparty::{Command, Lab, MAX_BYTES, Preview, Results, View, oms, verdict},
    invalid,
};

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Tab {
    #[default]
    Findings,
    Coverage,
    Untested,
    Timeline,
}

pub(super) struct Panel {
    tab: Tab,
    path: String,
    query: String,
    raw_version: Version,
    generation: u64,
    selected: Option<u64>,
    focus: Option<u64>,
    base: Option<u64>,
    tag: Option<u32>,
    links: Vec<u64>,
    reason: String,
    reveal: bool,
    scenario: Scenario,
    deadline: u64,
    preview: Option<Preview>,
    notice: String,
    prepare: bool,
    oms: OmsForm,
}

struct OmsForm {
    open: bool,
    client: Option<i64>,
    venue: Option<i64>,
    symbol: String,
    side: String,
    qty: u64,
    price: String,
    extra: String,
    deadline: u64,
    only: Option<oms::Scenario>,
}

impl Default for OmsForm {
    fn default() -> Self {
        Self {
            open: false,
            client: None,
            venue: None,
            symbol: "AAPL".into(),
            side: "1".into(),
            qty: 100,
            price: "100.25".into(),
            extra: String::new(),
            deadline: 5000,
            only: None,
        }
    }
}

impl OmsForm {
    fn terms(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("Symbol");
            ui.add(egui::TextEdit::singleline(&mut self.symbol).desired_width(80.0));
            ComboBox::from_id_salt("oms_side")
                .selected_text(if self.side == "2" { "Sell" } else { "Buy" })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.side, "1".into(), "Buy");
                    ui.selectable_value(&mut self.side, "2".into(), "Sell");
                });
        });
        ui.horizontal(|ui| {
            ui.label("Quantity");
            ui.add(
                egui::DragValue::new(&mut self.qty)
                    .range(10..=1_000_000_000)
                    .speed(10),
            );
            ui.label("Limit price");
            ui.add(egui::TextEdit::singleline(&mut self.price).desired_width(80.0));
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.extra)
                .hint_text("Additional tags: 1=ACCOUNT;100=XNAS")
                .desired_width(ui.available_width()),
        );
        ui.add(
            egui::DragValue::new(&mut self.deadline)
                .range(1..=60000)
                .prefix("Deadline ")
                .suffix(" ms"),
        );
        ComboBox::from_id_salt("oms_case")
            .selected_text(self.only.map_or("All scenarios", oms::Scenario::title))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.only, None, "All scenarios");
                for scenario in oms::Scenario::ALL {
                    ui.selectable_value(&mut self.only, Some(scenario), scenario.title());
                }
            });
    }

    fn config(&self) -> Option<oms::Config> {
        Some(oms::Config {
            client: self.client?,
            venue: self.venue?,
            symbol: self.symbol.clone(),
            side: self.side.clone(),
            qty: self.qty,
            price: self.price.clone(),
            extra: self.extra.clone(),
            reply_ms: self.deadline,
            only: self.only,
        })
    }
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            tab: Tab::Findings,
            path: String::new(),
            query: String::new(),
            raw_version: Version::Fix44,
            generation: 0,
            selected: None,
            focus: None,
            base: None,
            tag: None,
            links: vec![],
            reason: String::new(),
            reveal: false,
            scenario: Scenario::TestRequest,
            deadline: 2000,
            preview: None,
            notice: String::new(),
            prepare: false,
            oms: OmsForm::default(),
        }
    }
}

impl Workspace {
    fn test_command(&mut self, c: Command) {
        self.tests.notice = self
            .store
            .counterparty(&self.sessions, &self.load_panel.coordinator, c)
            .err()
            .map_or_default(|e| e.to_string());
    }
    pub(super) fn analyze_history(&mut self, focus: Option<i64>) {
        if let Some(profile) = self.selected {
            self.view = WorkspaceView::Tests;
            self.tests.focus = focus.and_then(|v| u64::try_from(v).ok());
            self.test_command(Command::History { profile, focus });
        }
    }

    pub(super) fn test_sources(&mut self, ui: &mut Ui) {
        let status = self.store.lab.status();
        ScrollArea::vertical()
            .id_salt("test_sources")
            .show(ui, |ui| {
                ui.separator();
                ui.strong("Evidence source");
                let mut selection = self.selected;
                let name = self
                    .selected()
                    .map_or("Select session", |p| p.profile.name.as_str());
                ComboBox::from_id_salt("test_profile")
                    .selected_text(name)
                    .show_ui(ui, |ui| {
                        for p in &self.profiles {
                            ui.selectable_value(&mut selection, Some(p.id), &p.profile.name);
                        }
                    });
                if selection != self.selected
                    && let Some(id) = selection
                {
                    self.select(id);
                    self.tests.preview = None;
                }
                if status.busy && ui.button("Stop").clicked() {
                    self.test_command(Command::Stop);
                }
                ui.add_enabled_ui(!status.busy, |ui| {
                    if let Some(profile) = self.selected {
                        if ui.button("Analyze history").clicked() {
                            self.analyze_history(None);
                        }
                        if ui.button("Observe live session").clicked() {
                            self.test_command(Command::Observe { profile });
                        }
                    }
                    self.test_files(ui, status.generation);
                    ui.separator();
                    ui.toggle_value(&mut self.tests.prepare, "Active tests · sends FIX");
                    if self.tests.prepare
                        && let Some(id) = self.selected
                    {
                        self.test_preview(ui, id);
                    }
                    ui.separator();
                    ui.toggle_value(&mut self.tests.oms.open, "OMS regression (DMA) · sends FIX");
                    if self.tests.oms.open {
                        self.oms_form(ui);
                    }
                });
                ui.label(&status.message);
                if !status.comparison.is_empty() {
                    ui.label(&status.comparison);
                }
                if !self.tests.notice.is_empty() {
                    ui.colored_label(self.palette().sell_bright, &self.tests.notice);
                }
            });
    }
    fn test_files(&mut self, ui: &mut Ui, generation: u64) {
        ui.separator();
        ui.label("JSONL, .fix or pipe log");
        ui.add(
            egui::TextEdit::singleline(&mut self.tests.path)
                .hint_text("Local file path")
                .desired_width(ui.available_width()),
        );
        ComboBox::from_label("Raw log")
            .selected_text(self.tests.raw_version.begin_string())
            .show_ui(ui, |ui| {
                for v in Version::ALL {
                    ui.selectable_value(&mut self.tests.raw_version, v, v.begin_string());
                }
            });
        if ui.button("Import recording").clicked() {
            self.tests.notice = self
                .tests
                .import(&self.store.lab)
                .err()
                .map_or_default(|e| e.to_string());
        }
        if self.store.lab.report().is_none() {
            return;
        }
        if ui.button("Set comparison baseline").clicked() {
            self.test_command(Command::Baseline { generation });
        }
        if ui.button("Replay offline").clicked() {
            self.test_command(Command::Replay { generation });
        }
        ui.label("Use a new path to save. Raw files can contain credentials and order data.");
        if ui.button("Save recording").clicked() {
            self.tests.notice = self
                .tests
                .save(&self.store.lab)
                .map_or_else(|e| e.to_string(), |()| "Recording saved".into());
        }
        if ui.button("Clear results").clicked() {
            self.test_command(Command::Clear);
        }
    }
    fn oms_form(&mut self, ui: &mut Ui) {
        ui.label(
            "Start both sessions in Workstation. Start the venue without execution automation. \
             Use dedicated sessions: every application message on them counts as part of the current scenario.",
        );
        let form = &mut self.tests.oms;
        for (label, role, choice) in [
            ("Client initiator", Role::Initiator, &mut form.client),
            ("Venue acceptor", Role::Acceptor, &mut form.venue),
        ] {
            let name = self
                .profiles
                .iter()
                .find(|p| Some(p.id) == *choice)
                .map_or("Select session", |p| p.profile.name.as_str());
            ComboBox::from_label(label)
                .selected_text(name)
                .show_ui(ui, |ui| {
                    for p in self.profiles.iter().filter(|p| p.profile.role == role) {
                        ui.selectable_value(choice, Some(p.id), &p.profile.name);
                    }
                });
        }
        form.terms(ui);
        if ui.button("Run OMS regression").clicked() {
            match form.config() {
                Some(config) => self.test_command(Command::Suite(config)),
                None => self.tests.notice = "Select a client and a venue session.".into(),
            }
        }
    }

    fn test_preview(&mut self, ui: &mut Ui, id: i64) {
        let panel = &mut self.tests;
        ui.label("Dedicated initiator only. Fresh TCP connection at sequence 1. The peer sequence can change.");
        let old = (panel.scenario, panel.deadline);
        ComboBox::from_id_salt("scenario")
            .selected_text(format!("{:?}", panel.scenario))
            .show_ui(ui, |ui| {
                for spec in fixreagent::catalogue().filter(|s| s.mode != Mode::Observe) {
                    ui.selectable_value(
                        &mut panel.scenario,
                        spec.scenario,
                        format!("{:?} · {:?}", spec.scenario, spec.mode),
                    );
                }
            });
        ui.add(
            egui::DragValue::new(&mut panel.deadline)
                .range(1..=60000)
                .suffix(" ms"),
        );
        if old != (panel.scenario, panel.deadline) {
            panel.preview = None;
        }
        if ui.button("Preview test").clicked() {
            panel.preview = match self.store.preview_test(id, panel.scenario, panel.deadline) {
                Ok(p) => {
                    panel.notice.clear();
                    Some(p)
                }
                Err(e) => {
                    panel.notice = e.to_string();
                    None
                }
            };
        }
        if let Some(p) = &panel.preview {
            if p.isolated {
                ui.colored_label(egui::Color32::ORANGE, "Disruptive · isolated session only");
            }
            ui.label(&p.target);
            ui.small("Templates. Time and IDs refresh at start.");
            for frame in &p.frames {
                ui.add(egui::Label::new(RichText::new(frame).monospace()).wrap());
            }
            if ui.button("Run test").clicked() {
                let command = Command::Run {
                    profile: id,
                    target: p.target.clone(),
                    scenario: p.scenario,
                    reply_ms: p.reply_ms,
                };
                panel.preview = None;
                self.test_command(command);
            }
        }
    }
}

impl Panel {
    fn import(&self, lab: &Lab) -> Result<()> {
        let mut bytes = Vec::new();
        std::fs::File::open(self.path.trim())?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("Recording exceeds 16 MiB."));
        }
        lab.import(bytes, self.raw_version)
    }
    fn save(&self, lab: &Lab) -> Result<()> {
        let data = lab.save(self.generation)?;
        let mut opts = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.create_new(true)
            .write(true)
            .open(self.path.trim())?
            .write_all(&data)?;
        Ok(())
    }
    pub(super) fn sync(&mut self, lab: &Lab) {
        let (generation, result) = lab.snapshot();
        if generation != self.generation {
            self.generation = generation;
            self.reason.clear();
            self.links.clear();
            self.selected = None;
            self.base = None;
            self.tag = None;
            self.reveal = false;
            if result.is_some()
                && let Some(id) = self.focus.take()
            {
                self.selected = Some(id);
                self.tab = Tab::Timeline;
            }
        }
    }
    fn oms_results(ui: &mut Ui, lab: &Lab) {
        let Some(report) = lab.suite() else {
            return;
        };
        ui.strong("OMS regression (DMA)");
        ui.label(format!(
            "{} ({}) → OMS → {} ({}) · {}",
            report.client,
            report.client_version,
            report.venue,
            report.venue_version,
            report.summary()
        ));
        ScrollArea::vertical()
            .id_salt("oms_results")
            .max_height(320.0)
            .show(ui, |ui| {
                for r in &report.results {
                    let color = match r.outcome {
                        oms::Outcome::Pass => egui::Color32::from_rgb(0x3f, 0xb9, 0x50),
                        oms::Outcome::Fail => egui::Color32::from_rgb(0xf8, 0x51, 0x49),
                        oms::Outcome::Inconclusive => egui::Color32::ORANGE,
                        oms::Outcome::Skipped => egui::Color32::GRAY,
                    };
                    let title =
                        RichText::new(format!("{:?} · {}", r.outcome, r.title)).color(color);
                    egui::CollapsingHeader::new(title)
                        .id_salt(("oms", r.scenario))
                        .show(ui, |ui| {
                            ui.label(&r.reason);
                            for note in &r.notes {
                                ui.colored_label(egui::Color32::ORANGE, note);
                            }
                            for line in &r.transcript {
                                let text = format!(
                                    "{:>5} ms {:?} {} {}",
                                    line.ms,
                                    line.leg,
                                    if line.sent { "→" } else { "←" },
                                    line.raw
                                );
                                ui.add(egui::Label::new(RichText::new(text).monospace()).wrap());
                            }
                        });
                }
            });
        ui.separator();
    }

    pub(super) fn results(&mut self, ui: &mut Ui, lab: &Lab) {
        ui.heading("FIX Conformance");
        Self::oms_results(ui, lab);
        let Ok(r) = lab.report_at(self.generation) else {
            ui.label("Analyze history, import a recording or observe a running session. These actions send no FIX messages.");
            ui.label("Results stay in memory until replaced or cleared.");
            return;
        };
        ui.label(format!(
            "{:?} · {} · {} events · {} ms · {} ms reply policy",
            r.source,
            r.version,
            r.rows.len(),
            r.end_ms,
            r.reply_ms
        ));
        for text in &r.limits {
            ui.colored_label(egui::Color32::ORANGE, *text);
        }
        ui.collapsing("Analysis details", |ui| {
            ui.monospace(format!(
                "FIXReagent {}\nDictionary {}",
                r.revision, r.digest
            ));
        });
        ui.horizontal_wrapped(|ui| {
            for (tab, name) in [
                (Tab::Findings, "Findings"),
                (Tab::Coverage, "Coverage"),
                (Tab::Untested, "Untested"),
                (Tab::Timeline, "Timeline"),
            ] {
                ui.selectable_value(&mut self.tab, tab, name);
            }
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .hint_text("Rule, verdict, 35=, 34=, tag, direction or time")
                .desired_width(ui.available_width()),
        );
        ui.separator();
        let query = self.query.to_lowercase();
        ScrollArea::vertical()
            .id_salt("test_results")
            .show(ui, |ui| {
                if self.tab == Tab::Timeline {
                    for e in &r.rows {
                        let label = format!(
                            "#{} +{} ms · {} 35={} 34={} {} · {:?}",
                            e.id, e.ms, e.flow, e.kind, e.seq, e.request, e.tags
                        );
                        if label.to_lowercase().contains(&query)
                            && ui
                                .selectable_label(self.selected == Some(e.id), label)
                                .clicked()
                        {
                            self.selected = Some(e.id);
                            self.reveal = false;
                        }
                    }
                } else {
                    self.cases(ui, &r, &query);
                }
            });
    }

    fn cases(&mut self, ui: &mut Ui, r: &Results, query: &str) {
        for c in &r.cases {
            if self.tab == Tab::Untested
                && !matches!(c.outcome, Outcome::Skipped | Outcome::Inconclusive)
            {
                continue;
            }
            if self.tab == Tab::Findings && matches!(c.outcome, Outcome::Skipped | Outcome::Pass) {
                continue;
            }
            let label = format!(
                "{} · {:?} · {:?}",
                verdict(c.outcome),
                c.spec.scenario,
                c.spec.mode
            );
            if !label.to_lowercase().contains(query) {
                continue;
            }
            if ui.button(&label).clicked() {
                let evidence = c.evidence.iter().filter(|v| v.outcome == c.outcome);
                let reason = evidence
                    .clone()
                    .next()
                    .map_or("No evidence", |v| v.reason.as_str());
                self.reason = format!(
                    "{label}\n{} · {}\nExpected {}\nObserved {reason}",
                    c.spec.reference, c.spec.given, c.spec.expect
                );
                self.links = evidence
                    .flat_map(|v| v.events.iter().map(|i| i.0))
                    .collect();
                self.select_evidence((c.spec.scenario == Scenario::TestRequest).then_some(112));
            }
            if c.spec.mode != Mode::Observe
                && ui
                    .small_button(if c.suggested {
                        "Suggested · Prepare test"
                    } else {
                        "Prepare test"
                    })
                    .clicked()
            {
                self.prepare = true;
                self.scenario = c.spec.scenario;
                self.preview = None;
            }
        }
        if self.tab == Tab::Findings {
            self.diagnostics(ui, r, query);
        }
    }

    fn diagnostics(&mut self, ui: &mut Ui, r: &Results, query: &str) {
        ui.separator();
        ui.strong("Diagnostics · both directions");
        if r.problems.is_empty() {
            ui.label("No additional diagnostics. Open Coverage for all scenarios.");
        }
        for p in &r.problems {
            let label = format!(
                "{} · {} · {} message{}",
                p.severity.label(),
                p.title,
                p.hits.len(),
                if p.hits.len() == 1 { "" } else { "s" }
            );
            if label.to_lowercase().contains(query) && ui.button(&label).clicked() {
                self.links = p.hits.iter().map(|h| h.id).collect();
                self.reason = format!(
                    "{label}\nWhat this means: {}\nWhy it matters: {}\nHow to fix: {}\nRule: {}",
                    p.what, p.why, p.fix, p.rule
                );
                self.select_evidence(p.tag);
            }
        }
    }
    fn select_evidence(&mut self, tag: Option<u32>) {
        self.tag = tag;
        self.selected = self.links.first().copied();
        self.base = None;
        self.reveal = false;
    }

    pub(super) fn evidence(&mut self, ui: &mut Ui, lab: &Lab) {
        ui.heading("Evidence");
        let Ok(r) = lab.report_at(self.generation) else {
            return;
        };
        ScrollArea::vertical()
            .id_salt("test_detail")
            .show(ui, |ui| {
                ui.label(&self.reason);
                self.context_rows(ui, &r);
                let Some(id) = self.selected else {
                    ui.label("Select a finding or timeline event.");
                    return;
                };
                if let Some(e) = r.rows.iter().find(|v| v.id == id) {
                    ui.separator();
                    ui.label(format!(
                        "#{} · {} / {} · +{} ms · {} · UTC ms {}",
                        e.id,
                        e.session,
                        e.connection,
                        e.ms,
                        e.flow,
                        e.utc_ms.map_or_else(|| "unknown".into(), |v| v.to_string())
                    ));
                }
                ui.checkbox(&mut self.reveal, "Show original bytes");
                let view = if self.reveal {
                    View::Original
                } else {
                    View::Full
                };
                let Ok(d) = r.inspect(id, self.base, view) else {
                    return;
                };
                if ui.small_button(format!("Compare from #{id}")).clicked() {
                    self.base = Some(id);
                }
                ui.strong("Fields");
                for f in &d.fields {
                    let text =
                        RichText::new(format!("{} {} = {}", f.tag, f.name, f.value)).monospace();
                    ui.label(if Some(f.tag) == self.tag {
                        text.strong().color(egui::Color32::YELLOW)
                    } else {
                        text
                    });
                }
                ui.strong(if self.reveal {
                    "Raw · original bytes"
                } else {
                    "Raw · credentials hidden"
                });
                ui.monospace(d.raw);
                if let Some(base) = self.base {
                    ui.strong(format!("Diff from #{base}"));
                    for diff in d.diff {
                        ui.label(format!("{:?} · tag {:?}", diff.kind, diff.tag));
                    }
                }
            });
    }
    fn context_rows(&mut self, ui: &mut Ui, r: &Results) {
        if let Some(start) = r
            .rows
            .iter()
            .position(|v| self.links.first() == Some(&v.id))
        {
            let linked_ids: std::collections::HashSet<_> = self.links.iter().copied().collect();
            for (i, e) in r.rows.iter().enumerate() {
                let linked = linked_ids.contains(&e.id);
                let first = &r.rows[start];
                let heartbeat = self.tag == Some(112)
                    && e.kind == "0"
                    && e.session == first.session
                    && e.connection == first.connection
                    && e.ms >= first.ms
                    && e.ms <= first.ms.saturating_add(r.reply_ms);
                if !linked && !heartbeat && i.abs_diff(start) > 3 {
                    continue;
                }
                let label = format!(
                    "{} #{} +{} ms {} 35={} {}",
                    if linked { "Evidence" } else { "Context" },
                    e.id,
                    e.ms,
                    e.flow,
                    e.kind,
                    e.request
                );
                if ui
                    .selectable_label(self.selected == Some(e.id), label)
                    .clicked()
                {
                    self.selected = Some(e.id);
                    self.reveal = false;
                }
            }
        }
    }
}

#[cfg(test)]
impl Panel {
    pub(super) fn set_file_for_test(&mut self, path: &std::path::Path) {
        self.path = path.to_string_lossy().into_owned();
    }
}
