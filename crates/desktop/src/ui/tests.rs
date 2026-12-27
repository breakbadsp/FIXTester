use std::fmt::Write as _;
use std::io::{Read, Write};

use super::kit;
use super::theme::Palette;
use super::{Workspace, WorkspaceView};
use egui::{ComboBox, RichText, ScrollArea, Stroke, Ui};
use fix_session::Role;
use fixreagent::{Mode, Outcome, Scenario, Version};
use fixtester_desktop::{
    Result,
    counterparty::{
        Command, Detail, Direction, Lab, MAX_BYTES, Preview, Problem, Results, Row, Severity,
        Summary, View, oms, plural, verdict,
    },
    invalid, status,
};

const SEVERITIES: [Severity; 3] = [Severity::MustFix, Severity::CouldNotCheck, Severity::Note];

fn severity_color(pal: Palette, s: Severity) -> (egui::Color32, egui::Color32) {
    match s {
        Severity::MustFix => (pal.sell_bright, pal.sell_fill),
        Severity::CouldNotCheck => (pal.warn, pal.warn_fill),
        Severity::Note => (pal.rx, pal.rx_fill),
    }
}

fn verdict_box(ui: &mut Ui, s: &Summary, pal: Palette) {
    let (stroke, fill) = s
        .level
        .map_or((pal.buy, pal.buy_fill), |l| severity_color(pal, l));
    egui::Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(6)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(&s.headline).strong().size(15.0).color(stroke));
            ui.label(&s.detail);
            if s.fix_first {
                ui.label("Start with Fix first: later results can depend on it.");
            }
        });
}

type Marks<'a> = [(u32, Option<&'a Problem>)];

/// The colour of a marked field, and the problem that marks it.
fn mark<'a>(
    marks: &Marks<'a>,
    tag: u32,
    pal: Palette,
) -> Option<(egui::Color32, Option<&'a Problem>)> {
    marks.iter().find(|(t, _)| *t == tag).map(|(_, p)| {
        (
            p.map_or(pal.warn, |p| severity_color(pal, p.severity).0),
            *p,
        )
    })
}

fn message_header(ui: &mut Ui, e: &Row, pal: Palette) {
    ui.separator();
    let kind = if e.kind.is_empty() {
        String::new()
    } else {
        format!(" · 35={}", e.kind)
    };
    let seq = if e.seq.is_empty() {
        String::new()
    } else {
        format!(" · 34={}", e.seq)
    };
    let head = format!(
        "Message #{}{kind} · {}{seq} · {}",
        e.id,
        e.direction.label(),
        e.time
    );
    ui.label(RichText::new(head).strong());
    let place = format!(
        "{} · {} / {} · +{} ms",
        e.flow, e.session, e.connection, e.ms
    );
    ui.label(RichText::new(place).small().color(pal.muted));
}

fn fields_grid(ui: &mut Ui, d: &Detail, marks: &Marks, pal: Palette) {
    ui.strong("Fields");
    egui::Grid::new("fields")
        .num_columns(3)
        .striped(true)
        .show(ui, |ui| {
            let row = |ui: &mut Ui, tag: u32, name: &str, value: &str| {
                let found = mark(marks, tag, pal);
                let paint = |t: RichText| match found {
                    Some((c, _)) => t.strong().color(c),
                    None => t,
                };
                ui.label(paint(RichText::new(tag.to_string()).monospace()));
                ui.label(paint(RichText::new(name)));
                ui.vertical(|ui| {
                    ui.label(paint(RichText::new(value).monospace()));
                    if let Some((c, Some(p))) = found {
                        let why = RichText::new(format!("! {}", p.title)).color(c);
                        ui.add(egui::Label::new(why).wrap());
                    }
                });
                ui.end_row();
            };
            for f in &d.fields {
                row(ui, f.tag, &f.name, &f.value);
            }
            for (tag, p) in marks {
                if p.is_some() && !d.fields.iter().any(|f| f.tag == *tag) {
                    row(ui, *tag, "", "Missing");
                }
            }
        });
}

fn raw_view(ui: &mut Ui, raw: &str, marks: &Marks, original: bool, pal: Palette) {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    for part in raw.split_inclusive('|') {
        let tag = part.split('=').next().and_then(|t| t.parse().ok());
        let marked = !original && tag.and_then(|t| mark(marks, t, pal)).is_some();
        let format = egui::TextFormat {
            font_id: font.clone(),
            color: if marked { pal.sell_bright } else { pal.text },
            background: if marked {
                pal.sell_fill
            } else {
                egui::Color32::TRANSPARENT
            },
            ..Default::default()
        };
        job.append(part, 0.0, format);
    }
    job.wrap.max_width = ui.available_width();
    ui.label(job);
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Tab {
    #[default]
    Findings,
    Coverage,
    Untested,
    Timeline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveChoice {
    Single(Scenario),
    AllSafe,
    All,
}

impl ActiveChoice {
    fn label(self) -> String {
        match self {
            Self::Single(s) => format!("{s:?}"),
            Self::AllSafe => "All safe scenarios".into(),
            Self::All => "All scenarios · incl. isolated".into(),
        }
    }
}

pub(super) struct Panel {
    tab: Tab,
    path: String,
    query: String,
    raw_version: Version,
    custom_tags: String,
    generation: u64,
    selected: Option<u64>,
    focus: Option<u64>,
    base: Option<u64>,
    tag: Option<u32>,
    links: Vec<u64>,
    reason: String,
    reveal: bool,
    private: bool,
    open: Option<usize>,
    problem: Option<usize>,
    show_all: std::collections::HashSet<usize>,
    severity: Option<Severity>,
    direction: Option<Direction>,
    kind: Option<String>,
    scenario: ActiveChoice,
    deadline: u64,
    preview: Option<Preview>,
    pub(super) notice: String,
    prepare: bool,
    oms: OmsForm,
    pub(super) faults: super::session_faults::Form,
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
    fn terms(&mut self, ui: &mut Ui, pal: &Palette) {
        ui.horizontal(|ui| {
            ui.label("Symbol");
            ui.add(egui::TextEdit::singleline(&mut self.symbol).desired_width(80.0));
            let sides = ["1", "2"].map(|code| (code, status::side(code).0));
            kit::segmented_code(ui, pal, &mut self.side, &sides);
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
            custom_tags: String::new(),
            generation: 0,
            selected: None,
            focus: None,
            base: None,
            tag: None,
            links: vec![],
            reason: String::new(),
            reveal: false,
            private: false,
            open: None,
            problem: None,
            show_all: std::collections::HashSet::new(),
            severity: None,
            direction: None,
            kind: None,
            scenario: ActiveChoice::Single(Scenario::TestRequest),
            deadline: 2000,
            preview: None,
            notice: String::new(),
            prepare: false,
            oms: OmsForm::default(),
            faults: super::session_faults::Form::default(),
        }
    }
}

impl Workspace {
    pub(super) fn test_command(&mut self, c: Command) {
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

    pub(super) fn analyze_dma_history(&mut self) {
        self.view = WorkspaceView::Tests;
        let selected_role = self.selected().map(|p| (p.id, p.profile.role));
        if self.tests.oms.client.is_none() {
            self.tests.oms.client = selected_role
                .filter(|(_, r)| *r == Role::Initiator)
                .map(|(id, _)| id)
                .or_else(|| {
                    self.profiles
                        .iter()
                        .find(|p| p.profile.role == Role::Initiator)
                        .map(|p| p.id)
                });
        }
        if self.tests.oms.venue.is_none() {
            self.tests.oms.venue = selected_role
                .filter(|(_, r)| *r == Role::Acceptor)
                .map(|(id, _)| id)
                .or_else(|| {
                    self.profiles
                        .iter()
                        .find(|p| p.profile.role == Role::Acceptor)
                        .map(|p| p.id)
                });
        }
        if let Some((client, venue)) = self.tests.oms.client.zip(self.tests.oms.venue) {
            self.test_command(Command::DmaHistory { client, venue });
        } else {
            self.tests.oms.open = true;
            self.tests.notice =
                "Select a client initiator and a venue acceptor session for DMA history.".into();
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
                    if ui.button("Analyze DMA history").clicked() {
                        self.analyze_dma_history();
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
                    self.session_faults_panel(ui);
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
        ui.horizontal_wrapped(|ui| {
            ui.label("Raw log");
            let versions = Version::ALL.map(|v| (v, v.begin_string()));
            kit::segmented(ui, &self.palette(), &mut self.tests.raw_version, &versions);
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
        let label = ui.label("Allowed tags and values");
        ui.add(
            egui::TextEdit::singleline(&mut self.tests.custom_tags)
                .hint_text("9001, 447=N")
                .desired_width(ui.available_width()),
        )
        .labelled_by(label.id);
        ui.small(
            "Both directions, this recording only. Clear the list and replay for standard checks.",
        );
        if ui.button("Replay offline").clicked() {
            self.test_command(Command::Replay {
                generation,
                custom_tags: Some(self.tests.custom_tags.clone()),
            });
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
        let pal = self.palette();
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
        form.terms(ui, &pal);
        let config = form.config();
        let pair = form.client.zip(form.venue);
        ui.horizontal(|ui| {
            let command = if ui.button("Run OMS regression").clicked() {
                config.map(Command::Suite)
            } else if ui.button("Analyze DMA pair").clicked() {
                pair.map(|(client, venue)| Command::DmaHistory { client, venue })
            } else {
                return;
            };
            match command {
                Some(command) => self.test_command(command),
                None => self.tests.notice = "Select a client and a venue session.".into(),
            }
        });
    }

    #[allow(clippy::too_many_lines)] // One panel, top to bottom.
    fn test_preview(&mut self, ui: &mut Ui, id: i64) {
        let panel = &mut self.tests;
        ui.label("Dedicated initiator only. Fresh TCP connection at sequence 1. The peer sequence can change.");
        let old = (panel.scenario, panel.deadline);
        ComboBox::from_id_salt("scenario")
            .selected_text(panel.scenario.label())
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut panel.scenario,
                    ActiveChoice::AllSafe,
                    "All safe scenarios · Active",
                );
                ui.selectable_value(
                    &mut panel.scenario,
                    ActiveChoice::All,
                    "All scenarios · incl. Isolated",
                );
                for spec in fixreagent::catalogue().filter(|s| s.mode != Mode::Observe) {
                    ui.selectable_value(
                        &mut panel.scenario,
                        ActiveChoice::Single(spec.scenario),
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
            let preview = match panel.scenario {
                ActiveChoice::Single(s) => self.store.preview_test(id, s, panel.deadline),
                ActiveChoice::AllSafe => self.store.preview_all(id, false, panel.deadline),
                ActiveChoice::All => self.store.preview_all(id, true, panel.deadline),
            };
            panel.preview = match preview {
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
                let command = match p.scenario {
                    Some(scenario) => Command::Run {
                        profile: id,
                        target: p.target.clone(),
                        scenario,
                        reply_ms: p.reply_ms,
                    },
                    None => Command::RunAll {
                        profile: id,
                        include_isolated: p.include_isolated,
                        target: p.target.clone(),
                        reply_ms: p.reply_ms,
                    },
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
            self.custom_tags = result.as_ref().map_or_default(|r| r.custom_tags.clone());
            self.reason.clear();
            self.links.clear();
            self.selected = None;
            self.base = None;
            self.tag = None;
            self.reveal = false;
            self.open = None;
            self.problem = None;
            self.show_all.clear();
            self.kind = None;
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
            "{} ({}) -> OMS -> {} ({}) · {}",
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
                                    if line.sent { "->" } else { "<-" },
                                    line.raw
                                );
                                ui.add(egui::Label::new(RichText::new(text).monospace()).wrap());
                            }
                        });
                }
            });
        ui.separator();
    }

    fn overview(ui: &mut Ui, r: &Results, pal: Palette) {
        verdict_box(ui, &r.summary, pal);
        ui.label(format!(
            "{:?} · {} · {} events · {} ms · {} ms reply policy",
            r.source,
            r.version,
            r.rows.len(),
            r.end_ms,
            r.reply_ms
        ));
        if !r.custom_tags.is_empty() {
            ui.label(format!("Allowed tags and values · {}", r.custom_tags));
        }
        for text in &r.limits {
            ui.colored_label(egui::Color32::ORANGE, *text);
        }
        ui.collapsing("Analysis details", |ui| {
            ui.monospace(format!(
                "FIXReagent {}\nDictionary {}",
                r.revision, r.digest
            ));
        });
    }

    pub(super) fn results(&mut self, ui: &mut Ui, lab: &Lab, pal: Palette) {
        ui.horizontal(|ui| {
            ui.heading("FIX Conformance");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.checkbox(&mut self.private, "Private mode")
                    .on_hover_text("Hide order, account and price values in results");
            });
        });
        Self::oms_results(ui, lab);
        super::session_faults::results(ui, lab, &pal);
        let Ok(r) = lab.report_at(self.generation) else {
            ui.label("Analyze history, import a recording or observe a running session. These actions send no FIX messages.");
            ui.label("Results stay in memory until replaced or cleared.");
            return;
        };
        Self::overview(ui, &r, pal);
        ui.horizontal_wrapped(|ui| {
            for (tab, name) in [
                (Tab::Findings, "Problems"),
                (Tab::Coverage, "Coverage"),
                (Tab::Untested, "Untested"),
                (Tab::Timeline, "Timeline"),
            ] {
                ui.selectable_value(&mut self.tab, tab, name);
            }
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .hint_text("Search problem, rule, tag, #message, 35= or 34=")
                .desired_width(ui.available_width()),
        );
        ui.separator();
        let query = self.query.to_lowercase();
        ScrollArea::vertical()
            .id_salt("test_results")
            .show(ui, |ui| match self.tab {
                Tab::Timeline => {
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
                            self.select_event(e.id);
                        }
                    }
                }
                Tab::Findings => self.problem_list(ui, &r, &query, pal),
                Tab::Coverage | Tab::Untested => self.cases(ui, &r, &query),
            });
    }

    fn cases(&mut self, ui: &mut Ui, r: &Results, query: &str) {
        for c in &r.cases {
            if self.tab == Tab::Untested
                && !matches!(c.outcome, Outcome::Skipped | Outcome::Inconclusive)
            {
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
                self.scenario = ActiveChoice::Single(c.spec.scenario);
                self.preview = None;
            }
        }
    }

    fn filters(&mut self, ui: &mut Ui, r: &Results, pal: Palette) {
        ui.horizontal_wrapped(|ui| {
            let labels: Vec<String> = SEVERITIES
                .iter()
                .map(|&s| {
                    let n = r.problems.iter().filter(|p| p.severity == s).count();
                    format!("{} {n}", s.label())
                })
                .collect();
            let severities: Vec<(Option<Severity>, &str)> = std::iter::once((None, "All"))
                .chain(
                    SEVERITIES
                        .iter()
                        .zip(&labels)
                        .map(|(&s, l)| (Some(s), l.as_str())),
                )
                .collect();
            kit::segmented(ui, &pal, &mut self.severity, &severities);
            ui.separator();
            let directions = [
                (None, "Both directions"),
                (Some(Direction::Sent), Direction::Sent.label()),
                (Some(Direction::Received), Direction::Received.label()),
            ];
            kit::segmented(ui, &pal, &mut self.direction, &directions);
        });
        let mut types: Vec<(&str, &str, usize)> = vec![];
        for p in &r.problems {
            match types.iter_mut().find(|(k, _, _)| *k == p.kind) {
                Some(t) => t.2 += 1,
                None => types.push((&p.kind, &p.message, 1)),
            }
        }
        if types.len() > 1 {
            types.sort_by_key(|t| t.1);
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.kind, None, "All types");
                for (kind, label, n) in types {
                    let chosen = self.kind.as_deref() == Some(kind);
                    if ui
                        .selectable_label(chosen, format!("{label} {n}"))
                        .clicked()
                    {
                        self.kind = Some(kind.to_owned());
                    }
                }
            });
        }
    }

    fn problem_list(&mut self, ui: &mut Ui, r: &Results, query: &str, pal: Palette) {
        self.filters(ui, r, pal);
        let matches = |p: &Problem| {
            self.severity.is_none_or(|s| p.severity == s)
                && self.direction.is_none_or(|d| p.direction == d)
                && self.kind.as_ref().is_none_or(|k| *k == p.kind)
                && (query.is_empty() || {
                    let ids: Vec<_> = p.hits.iter().map(|h| format!("#{}", h.id)).collect();
                    format!("{} {} {:?} {}", p.title, p.rule, p.tag, ids.join(" "))
                        .to_lowercase()
                        .contains(query)
                })
        };
        let shown: Vec<usize> = (0..r.problems.len())
            .filter(|&i| matches(&r.problems[i]))
            .collect();
        if shown.is_empty() {
            ui.label(if r.problems.is_empty() {
                "No problems found. Open Coverage to see every scenario."
            } else {
                "No problems match these filters."
            });
        }
        for s in SEVERITIES {
            let group: Vec<usize> = shown
                .iter()
                .copied()
                .filter(|&i| r.problems[i].severity == s)
                .collect();
            if group.is_empty() {
                continue;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(s.label().to_uppercase())
                    .strong()
                    .color(pal.muted),
            );
            for i in group {
                self.card(ui, r, i, pal);
            }
        }
    }

    fn card(&mut self, ui: &mut Ui, r: &Results, i: usize, pal: Palette) {
        let p = &r.problems[i];
        let open = self.open == Some(i);
        let color = severity_color(pal, p.severity).0;
        egui::Frame::group(ui.style())
            .stroke(Stroke::new(1.0, if open { pal.accent } else { pal.border }))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(p.severity.label()).strong().color(color));
                    if p.fix_first {
                        ui.label(RichText::new("Fix first").strong().color(pal.sell_bright));
                    }
                    ui.label(
                        RichText::new(format!("{:?} · {}", p.area, p.direction.label()))
                            .color(pal.muted),
                    );
                    ui.label(RichText::new(plural(p.hits.len(), "message")).strong());
                });
                let title = egui::Button::new(RichText::new(&p.title).strong())
                    .frame(false)
                    .wrap();
                if ui.add(title).clicked() {
                    if open {
                        self.open = None;
                    } else if let Some(h) = p.hits.first() {
                        self.focus_problem(r, i, h.id);
                    }
                }
                if let (Some(first), Some(last)) = (
                    p.hits.first().and_then(|h| r.row(h.id)),
                    p.hits.last().and_then(|h| r.row(h.id)),
                ) {
                    let mut text = format!("First #{} at {}", first.id, first.time);
                    if p.hits.len() > 1 {
                        let _ = write!(text, " · last #{} at {}", last.id, last.time);
                    }
                    ui.label(RichText::new(text).color(pal.muted));
                }
                if open {
                    ui.separator();
                    self.problem_body(ui, r, i, pal);
                }
            });
    }

    fn problem_body(&mut self, ui: &mut Ui, r: &Results, i: usize, pal: Palette) {
        let p = &r.problems[i];
        egui::Grid::new(("explain", i))
            .num_columns(2)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                for (key, value) in [
                    ("What this means", &p.what),
                    ("Why it matters", &p.why),
                    ("How to fix", &p.fix),
                ] {
                    ui.label(RichText::new(key).color(pal.muted));
                    ui.add(egui::Label::new(value.as_str()).wrap());
                    ui.end_row();
                }
                ui.label(RichText::new("Rule").color(pal.muted));
                ui.monospace(&p.rule);
                ui.end_row();
            });
        ui.label(
            RichText::new("Messages with this problem · select one to see its fields").strong(),
        );
        let limit = if self.show_all.contains(&i) {
            p.hits.len()
        } else {
            5
        };
        self.hit_grid(ui, r, i, limit, pal);
        if p.hits.len() > limit
            && ui
                .link(format!("Show all {} messages", p.hits.len()))
                .clicked()
        {
            self.show_all.insert(i);
        }
    }

    fn hit_grid(&mut self, ui: &mut Ui, r: &Results, i: usize, limit: usize, pal: Palette) {
        let p = &r.problems[i];
        egui::Grid::new(("hits", i))
            .striped(true)
            .num_columns(6)
            .show(ui, |ui| {
                for head in ["Msg", "Time", "Direction", "Type", "Seq (34)", "Observed"] {
                    ui.label(RichText::new(head).color(pal.muted));
                }
                ui.end_row();
                for h in p.hits.iter().take(limit) {
                    let Some(row) = r.row(h.id) else {
                        continue;
                    };
                    let chosen = self.selected == Some(h.id) && self.problem == Some(i);
                    if ui.selectable_label(chosen, format!("#{}", h.id)).clicked() {
                        self.focus_problem(r, i, h.id);
                    }
                    ui.monospace(&row.time);
                    ui.label(row.direction.label());
                    ui.monospace(if row.kind.is_empty() {
                        row.flow.clone()
                    } else {
                        format!("35={}", row.kind)
                    });
                    ui.monospace(&row.seq);
                    let observed = if self.private && !p.public {
                        "hidden".to_owned()
                    } else {
                        h.observed.clone()
                    };
                    let others = r.problems_for(h.id).count().saturating_sub(1);
                    ui.monospace(if others > 0 {
                        format!("{observed} · +{}", plural(others, "other problem"))
                    } else {
                        observed
                    });
                    ui.end_row();
                }
            });
    }

    fn focus_problem(&mut self, r: &Results, i: usize, id: u64) {
        self.open = Some(i);
        self.problem = Some(i);
        self.selected = Some(id);
        self.tag = r.problems.get(i).and_then(|p| p.tag);
        self.base = None;
        self.reveal = false;
        self.links.clear();
        self.reason.clear();
    }

    fn select_event(&mut self, id: u64) {
        self.selected = Some(id);
        self.problem = None;
        self.tag = None;
        self.reveal = false;
    }

    fn select_evidence(&mut self, tag: Option<u32>) {
        self.tag = tag;
        self.problem = None;
        self.selected = self.links.first().copied();
        self.base = None;
        self.reveal = false;
    }

    fn also_in_message(&mut self, ui: &mut Ui, r: &Results, id: u64, pal: Palette) {
        let others: Vec<(usize, &Problem)> = r
            .problems_for(id)
            .filter(|(i, _)| Some(*i) != self.problem)
            .collect();
        if others.is_empty() {
            return;
        }
        ui.label(RichText::new("Also in this message:").color(pal.muted));
        for (i, p) in others {
            let text = RichText::new(format!("Also: {}", p.title))
                .color(severity_color(pal, p.severity).0);
            if ui.add(egui::Button::new(text).wrap()).clicked() {
                self.focus_problem(r, i, id);
            }
        }
    }

    pub(super) fn evidence(&mut self, ui: &mut Ui, lab: &Lab, pal: Palette) {
        ui.heading("Evidence");
        let Ok(r) = lab.report_at(self.generation) else {
            return;
        };
        ScrollArea::vertical()
            .id_salt("test_detail")
            .show(ui, |ui| {
                if !self.reason.is_empty() {
                    ui.label(&self.reason);
                }
                self.context_rows(ui, &r);
                let Some(id) = self.selected else {
                    ui.label("Select a problem or timeline event.");
                    return;
                };
                if let Some(e) = r.row(id) {
                    message_header(ui, e, pal);
                }
                self.also_in_message(ui, &r, id, pal);
                let mine: Vec<(usize, &Problem)> = r.problems_for(id).collect();
                ui.horizontal(|ui| {
                    if ui.small_button(format!("Compare from #{id}")).clicked() {
                        self.base = Some(id);
                    }
                    if !self.private {
                        ui.checkbox(&mut self.reveal, "Show original bytes");
                    }
                });
                let view = if self.private {
                    View::Private
                } else if self.reveal {
                    View::Original
                } else {
                    View::Full
                };
                let Ok(d) = r.inspect(id, self.base, view) else {
                    return;
                };
                let mut marks: Vec<(u32, Option<&Problem>)> = vec![];
                let tags = mine
                    .iter()
                    .filter_map(|(_, p)| p.tag.map(|t| (t, Some(*p))));
                for (t, p) in tags.chain(self.tag.map(|t| (t, None))) {
                    if !marks.iter().any(|(b, _)| *b == t) {
                        marks.push((t, p));
                    }
                }
                fields_grid(ui, &d, &marks, pal);
                ui.strong(match view {
                    View::Private => "Raw · private mode",
                    View::Original => "Raw · original bytes",
                    View::Full => "Raw · credentials hidden",
                });
                raw_view(ui, &d.raw, &marks, view == View::Original, pal);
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
