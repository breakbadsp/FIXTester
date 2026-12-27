//! The Session faults panel of FIX Conformance.
use super::Workspace;
use super::kit;
use super::theme::Palette;
use egui::{ComboBox, RichText, ScrollArea, Ui};
use fix_session::Role;
use fixtester_desktop::counterparty::session_faults::{
    Config, Outcome, Preview, Scenario, Secret, Side,
};
use fixtester_desktop::counterparty::{Command, Lab};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Safe,
    All,
    One(Scenario),
}

impl Choice {
    fn label(self) -> String {
        match self {
            Self::Safe => "All safe scenarios".into(),
            Self::All => "All scenarios (incl. disruptive)".into(),
            Self::One(scenario) => {
                let spec = scenario.spec();
                let mark = if spec.disruptive {
                    "Disruptive · "
                } else {
                    ""
                };
                format!("{mark}{}", spec.title)
            }
        }
    }
}

pub(super) struct Form {
    open: bool,
    choice: Choice,
    reply_ms: u64,
    connect_ms: u64,
    first_seq: u64,
    username: String,
    password: String,
    /// The approved settings and their preview.
    preview: Option<(Config, Preview)>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            open: false,
            choice: Choice::Safe,
            reply_ms: 5000,
            connect_ms: 60_000,
            first_seq: 1,
            username: String::new(),
            password: String::new(),
            preview: None,
        }
    }
}

impl Form {
    fn config(&self, profile: i64, side: Side) -> Config {
        let client = side == Side::Client;
        Config {
            profile,
            only: match self.choice {
                Choice::One(scenario) => Some(scenario),
                Choice::Safe | Choice::All => None,
            },
            disruptive: self.choice == Choice::All,
            reply_ms: self.reply_ms,
            connect_ms: self.connect_ms,
            first_seq: self.first_seq,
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

    fn scenario(&mut self, ui: &mut Ui, side: Side) {
        if let Choice::One(scenario) = self.choice
            && !scenario.spec().runs_on(side)
        {
            self.choice = Choice::Safe;
        }
        ComboBox::from_id_salt("fault_case")
            .selected_text(self.choice.label())
            .show_ui(ui, |ui| {
                for choice in [Choice::Safe, Choice::All] {
                    ui.selectable_value(&mut self.choice, choice, choice.label());
                }
                let mut group = "";
                for spec in Scenario::catalogue().filter(|s| s.runs_on(side)) {
                    if spec.group != group {
                        group = spec.group;
                        ui.strong(group);
                    }
                    let choice = Choice::One(spec.scenario);
                    ui.selectable_value(&mut self.choice, choice, choice.label());
                }
            });
    }

    fn terms(&mut self, ui: &mut Ui, side: Side) {
        ui.add(
            egui::DragValue::new(&mut self.reply_ms)
                .range(1..=60_000)
                .prefix("Deadline ")
                .suffix(" ms"),
        );
        if side == Side::Venue {
            ui.add(
                egui::DragValue::new(&mut self.connect_ms)
                    .range(1_000..=600_000)
                    .prefix("Wait for the peer ")
                    .suffix(" ms"),
            )
            .on_hover_text("Use more than the peer's reconnect interval.");
        }
        ui.add(
            egui::DragValue::new(&mut self.first_seq)
                .range(1..=1_000_000_000)
                .prefix("First MsgSeqNum "),
        )
        .on_hover_text("The MsgSeqNum that the peer expects from us");
        if side == Side::Client {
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
    }
}

impl Workspace {
    pub(super) fn session_faults_panel(&mut self, ui: &mut Ui) {
        ui.toggle_value(&mut self.tests.faults.open, "Session faults · sends FIX");
        let Some((id, role)) = self.selected().map(|p| (p.id, p.profile.role)) else {
            return;
        };
        if !self.tests.faults.open {
            return;
        }
        let side = match role {
            Role::Initiator => Side::Client,
            Role::Acceptor => Side::Venue,
        };
        ui.label(match side {
            Side::Client => "FIXTester connects to the peer as the client.",
            Side::Venue => "FIXTester waits for the peer's outbound session as the venue.",
        });
        ui.label(
            "Use a dedicated test profile that is stopped in Workstation. Most scenarios drop the \
             peer session, and the peer must connect again for the next one.",
        );
        let form = &mut self.tests.faults;
        form.scenario(ui, side);
        form.terms(ui, side);
        let config = form.config(id, side);
        if form.preview.as_ref().is_some_and(|(old, _)| *old != config) {
            form.preview = None;
        }
        if ui.button("Preview session faults").clicked() {
            match self.store.preview_faults(&config) {
                Ok(preview) => {
                    self.tests.notice.clear();
                    self.tests.faults.preview = Some((config, preview));
                }
                Err(e) => self.tests.notice = e.to_string(),
            }
        }
        let warn = self.palette().warn;
        let Some((config, preview)) = &self.tests.faults.preview else {
            return;
        };
        if preview.isolated {
            ui.colored_label(warn, "Disruptive · dedicated test session only");
        }
        ui.label(&preview.target);
        ui.small("Templates. Time, IDs and numbers refresh at start.");
        for frame in &preview.frames {
            ui.add(egui::Label::new(RichText::new(frame).monospace()).wrap());
        }
        if ui.button("Run session faults").clicked() {
            let command = Command::SessionFaults(Config {
                target: preview.target.clone(),
                ..config.clone()
            });
            self.tests.faults.preview = None;
            self.test_command(command);
        }
    }
}

pub(super) fn results(ui: &mut Ui, lab: &Lab, pal: &Palette) {
    let Some(report) = lab.faults() else {
        return;
    };
    ui.strong("Session faults");
    ui.label(format!(
        "{} ({}) · {}",
        report.profile,
        report.version,
        report.summary()
    ));
    ScrollArea::vertical()
        .id_salt("fault_results")
        .max_height(ui.available_height() / 2.0)
        .show(ui, |ui| {
            for r in &report.results {
                let color = match r.outcome {
                    Outcome::Pass => kit::colors(kit::Tone::Positive, pal).0,
                    Outcome::Fail => pal.sell_bright,
                    Outcome::Inconclusive => pal.warn,
                    Outcome::Skipped => pal.muted,
                };
                let title = format!("{:?} · {}", r.outcome, r.title);
                egui::CollapsingHeader::new(RichText::new(title).color(color))
                    .id_salt(("fault", r.scenario))
                    .show(ui, |ui| {
                        ui.label(format!("Expected: {} · {}", r.expected, r.reference));
                        if !r.reaction.is_empty() {
                            ui.label(format!("Reaction: {}", r.reaction));
                        }
                        ui.label(&r.reason);
                        for note in &r.notes {
                            ui.colored_label(pal.warn, note);
                        }
                        for line in &r.transcript {
                            let arrow = if line.sent { "->" } else { "<-" };
                            let text = format!("{:>5} ms {arrow} {}", line.ms, line.raw);
                            ui.add(egui::Label::new(RichText::new(text).monospace()).wrap());
                        }
                    });
            }
        });
    ui.separator();
}
