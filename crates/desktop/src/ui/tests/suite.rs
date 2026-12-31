//! The form of the OMS regression suite and its test profile.
use super::write_new;
use crate::ui::Workspace;
use egui::{ComboBox, Grid, TextEdit, Ui};
use fix_session::Role;
use fixtester_desktop::counterparty::oms::{
    Config, Input, Layer, Level, Outage, Scenario, ScenarioGroup, System,
};
use fixtester_desktop::design::field;
use fixtester_desktop::load::{LoadGlobals, LoadGlobalsBook, globals};
use fixtester_desktop::store::Store;
use fixtester_desktop::{Result, counterparty::Command, invalid};

/// The largest profile file to read.
const FILE_MAX: u64 = 1024 * 1024;

#[derive(Default)]
pub(super) struct Form {
    pub open: bool,
    pub client: Option<i64>,
    pub venue: Option<i64>,
    /// The working copy. A run uses it as it is, saved or not.
    group: LoadGlobals,
    book: LoadGlobalsBook,
    advanced: bool,
    listed: bool,
    level: Level,
    only: Option<Scenario>,
    /// How many orders run at the same time, and the seed of their mix. Blank for the defaults.
    together: String,
    seed: String,
    outage: Option<Outage>,
    reconnect: String,
    path: String,
}

fn shown(text: &str) -> &str {
    if text.is_empty() { "—" } else { text }
}

fn title(level: Level) -> &'static str {
    match level {
        Level::All => "Every scenario",
        Level::Group(group) => group.title(),
        Level::Scenario(scenario) => scenario.title(),
    }
}

fn choice(input: &Input, code: &str) -> &'static str {
    let found = input.choices.iter().find(|(own, _)| *own == code);
    found.map_or("", |(_, name)| *name)
}

/// Draws one text field or one choice for each input. `above` holds what a blank value becomes.
fn fields(ui: &mut Ui, id: &str, inputs: &[Input], values: Vec<&mut String>, above: &[&String]) {
    Grid::new(id).num_columns(2).show(ui, |ui| {
        for (at, (input, value)) in inputs.iter().zip(values).enumerate() {
            if input.key == "allowed" {
                continue;
            }
            let label = ui.label(input.label);
            let inherited = above.get(at).map_or("", |v| v.as_str());
            if input.choices.is_empty() {
                let hint = if inherited.is_empty() {
                    input.hint
                } else {
                    inherited
                };
                let edit = if input.key == "legs" {
                    TextEdit::multiline(value).desired_rows(2)
                } else {
                    TextEdit::singleline(value)
                };
                ui.add(edit.hint_text(hint).desired_width(ui.available_width()))
                    .labelled_by(label.id)
                    .on_hover_text(input.hint);
            } else {
                let shown = if value.is_empty() {
                    choice(input, inherited)
                } else {
                    choice(input, value)
                };
                let combo = ComboBox::from_id_salt((id, input.key)).selected_text(shown);
                let combo = combo.show_ui(ui, |ui| {
                    let blank = format!("Default: {}", choice(input, inherited));
                    ui.selectable_value(value, String::new(), blank);
                    for (code, name) in input.choices {
                        ui.selectable_value(value, (*code).to_owned(), *name);
                    }
                });
                combo.response.labelled_by(label.id);
            }
            ui.end_row();
        }
    });
}

fn number<T: std::str::FromStr>(name: &str, text: &str) -> Result<Option<T>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let number = text.parse();
    number
        .map(Some)
        .map_err(|_| invalid(format!("{name} is not a number that the suite can use.")))
}

impl Form {
    fn load(&mut self, group: LoadGlobals) {
        self.group = group.for_suite();
        self.level = Level::All;
    }

    /// Starts from the default profile, which load tests use as well.
    fn load_default(&mut self, store: &Store) -> Result<()> {
        self.book = globals::load_book(store)?;
        self.load(self.book.default_group().cloned().unwrap_or_default());
        Ok(())
    }

    fn save(&mut self, store: &Store) -> Result<()> {
        let label = self.group.label.trim().to_owned();
        globals::save_group(store, self.group.clone(), false)?;
        self.book = globals::load_book(store)?;
        if let Some(saved) = self.book.group(&label).cloned() {
            let level = self.level;
            self.load(saved);
            self.level = level;
        }
        Ok(())
    }

    fn import(&mut self) -> Result<()> {
        use std::io::Read;
        let mut text = String::new();
        std::fs::File::open(self.path.trim())?
            .take(FILE_MAX + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > FILE_MAX {
            return Err(invalid("The test profile exceeds 1 MiB."));
        }
        self.load(LoadGlobals::from_json(&text)?);
        Ok(())
    }

    /// Returns the result of an action to show, if there was one.
    fn profile(&mut self, ui: &mut Ui, store: &Store) -> Option<Result<&'static str>> {
        let mut done = None;
        ui.horizontal(|ui| {
            let mut chosen = None;
            let combo = ComboBox::from_label("Global profile")
                .selected_text(if self.group.label.is_empty() {
                    "New"
                } else {
                    &self.group.label
                })
                .show_ui(ui, |ui| {
                    if !self.listed {
                        match globals::load_book(store) {
                            Ok(book) => self.book = book,
                            Err(e) => done = Some(Err(e)),
                        }
                    }
                    if ui.selectable_label(false, "New").clicked() {
                        chosen = Some(LoadGlobals::default());
                    }
                    for group in &self.book.groups {
                        let current = group.label == self.group.label;
                        if ui.selectable_label(current, &group.label).clicked() {
                            chosen = Some(group.clone());
                        }
                    }
                });
            self.listed = combo.inner.is_some();
            if ui
                .button("Use default")
                .on_hover_text("Reload the default group from Load & Benchmark")
                .clicked()
            {
                done = Some(
                    self.load_default(store)
                        .map(|()| "Loaded default settings."),
                );
            }
            if let Some(group) = chosen {
                self.load(group);
            }
        });
        self.tags(ui);
        ui.toggle_value(&mut self.advanced, "Advanced settings");
        if self.advanced {
            done = self.edit_profile(ui, store).or(done);
            self.settings(ui);
        }
        if self.advanced
            || self.outage.is_some()
            || !self.together.is_empty()
            || !self.seed.is_empty()
        {
            self.mix(ui);
            self.outage(ui);
        }
        done
    }

    fn tags(&mut self, ui: &mut Ui) {
        let suite = self.group.suite.get_or_insert_default();
        ui.label(format!(
            "Symbols {} · Customers {} · Account {}",
            shown(&self.group.symbols),
            shown(&suite.all.customer),
            shown(&suite.all.account)
        ));
        for (label, hint, value) in [
            (
                "Global tags",
                "109=CLIENT;9001=DESK",
                &mut self.group.additional_tags,
            ),
            (
                "Allowed tags and values",
                "9001, 447=N, D:109",
                &mut suite.system.allowed,
            ),
        ] {
            ui.horizontal(|ui| {
                let caption = ui.label(label);
                if ui
                    .small_button("Clear")
                    .on_hover_text(format!("Clear {label} in the working copy"))
                    .clicked()
                {
                    value.clear();
                }
                ui.add(
                    TextEdit::singleline(value)
                        .hint_text(hint)
                        .desired_width(ui.available_width()),
                )
                .labelled_by(caption.id);
            });
        }
        ui.small("Changes stay in this copy until saved. D:109 keeps tag 109 version and placement findings on 35=D as notes for both legs.");
    }

    fn edit_profile(&mut self, ui: &mut Ui, store: &Store) -> Option<Result<&'static str>> {
        let mut done = None;
        ui.horizontal(|ui| {
            let label = ui.label("Label");
            ui.add(TextEdit::singleline(&mut self.group.label).desired_width(field::MD))
                .labelled_by(label.id);
            if ui.button("Save profile").clicked() {
                done = Some(self.save(store).map(|()| "Test profile saved."));
            }
        });
        ui.collapsing("Import or export", |ui| {
            let label = ui.label("Profile file");
            ui.add(
                TextEdit::singleline(&mut self.path)
                    .hint_text("Local file path")
                    .desired_width(ui.available_width()),
            )
            .labelled_by(label.id);
            ui.horizontal(|ui| {
                if ui.button("Import profile").clicked() {
                    done = Some(
                        self.import()
                            .map(|()| "Test profile imported, not saved yet."),
                    );
                }
                if ui.button("Export profile").clicked() {
                    let text = self.group.to_json();
                    let written = text.and_then(|text| write_new(&self.path, text.as_bytes()));
                    done = Some(written.map(|()| "Test profile exported."));
                }
            });
        });
        done
    }

    fn settings(&mut self, ui: &mut Ui) {
        ui.collapsing("System under test", |ui| {
            if let Some(suite) = &mut self.group.suite {
                let values = suite.system.values_mut();
                fields(ui, "oms_system", System::INPUTS, values, &[]);
            }
        });
        let suite = self.group.suite.get_or_insert_default();
        let mark = |level| {
            let own = level != Level::All && suite.has(level);
            format!(
                "{}{}",
                title(level),
                if own { " · has settings" } else { "" }
            )
        };
        ComboBox::from_label("Settings for")
            .selected_text(mark(self.level))
            .width(ui.available_width() * 0.6)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.level, Level::All, title(Level::All));
                for group in ScenarioGroup::ALL {
                    let level = Level::Group(group);
                    ui.separator();
                    ui.selectable_value(&mut self.level, level, mark(level));
                    for scenario in Scenario::ALL {
                        let level = Level::Scenario(scenario);
                        if scenario.group() == group {
                            let text = format!("    {}", mark(level));
                            ui.selectable_value(&mut self.level, level, text);
                        }
                    }
                }
            });
        let above = self.group.inherited(self.level);
        let Some(suite) = &mut self.group.suite else {
            return;
        };
        let values = suite.layer_mut(self.level).values_mut();
        fields(ui, "oms_layer", Layer::INPUTS, values, &above.values());
    }

    fn mix(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            for (name, hint, help, value) in [
                (
                    "Orders at the same time",
                    "1",
                    "Mixes the messages of up to 10 scenarios on the same two sessions.",
                    &mut self.together,
                ),
                (
                    "Seed",
                    "New",
                    "The seed in a result repeats its mix.",
                    &mut self.seed,
                ),
            ] {
                let label = ui.label(name);
                let edit = TextEdit::singleline(value).hint_text(hint);
                ui.add(edit.desired_width(field::SM))
                    .labelled_by(label.id)
                    .on_hover_text(help);
            }
        });
    }

    fn outage(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ComboBox::from_label("Outage test")
                .selected_text(self.outage.map_or("None", Outage::title))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.outage, None, "None");
                    for outage in Outage::ALL {
                        ui.selectable_value(&mut self.outage, Some(outage), outage.title());
                    }
                })
                .response
                .on_hover_text(
                    "Drops the connections or restarts the OMS while orders are open. It replaces the scenarios.",
                );
            let label = ui.label("Reconnect (ms)");
            let edit = TextEdit::singleline(&mut self.reconnect).hint_text("60000");
            ui.add(edit.desired_width(field::SM))
                .labelled_by(label.id)
                .on_hover_text("How long the OMS has to log on again after an outage.");
        });
        if self.outage == Some(Outage::RestartCommand) {
            let suite = self.group.suite.as_ref();
            let command = suite.map_or("", |suite| suite.system.restart_command.trim());
            ui.label(if command.is_empty() {
                "Enter the restart command under System under test.".to_owned()
            } else {
                format!("Runs on this computer: {command}")
            });
        }
    }

    fn config(&self, preflight: bool) -> Result<Config> {
        let (client, venue) = self.sessions()?;
        let mut config = Config {
            client,
            venue,
            only: self.only,
            profile: serde_json::to_value(&self.group).ok(),
            preflight,
            ..Config::default()
        };
        if !preflight {
            config.together = number("Orders at the same time", &self.together)?;
            config.seed = number("Seed", &self.seed)?;
            config.outage = self.outage;
            config.reconnect_ms = number("Reconnect", &self.reconnect)?.unwrap_or_default();
        }
        Ok(config)
    }

    fn preview(&mut self, ui: &mut Ui, profiles: &[fixtester_desktop::store::SavedProfile]) {
        let session = |id| profiles.iter().find(|p| Some(p.id) == id);
        if let (Some(client), Some(venue)) = (session(self.client), session(self.venue)) {
            let order = self
                .config(true)
                .and_then(|cfg| cfg.setup_preview(client, venue));
            ui.label("Check setup order");
            match order {
                Ok(text) => {
                    ui.monospace(text);
                }
                Err(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                    if ui.button("Edit scenario settings").clicked() {
                        self.advanced = true;
                        self.level = self.only.map_or(Level::All, Level::Scenario);
                    }
                }
            }
        }
    }

    fn sessions(&self) -> Result<(i64, i64)> {
        self.client
            .zip(self.venue)
            .ok_or_else(|| invalid("Select a client and a venue session."))
    }
}

impl Workspace {
    pub(super) fn oms_form(&mut self, ui: &mut Ui) {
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
        if form.group.suite.is_none()
            && let Err(e) = form.load_default(&self.store)
        {
            self.tests.notice = e.to_string();
            form.load(LoadGlobals::default());
        }
        if let Some(done) = form.profile(ui, &self.store) {
            self.tests.notice = done.map_or_else(|e| e.to_string(), str::to_owned);
        }
        ComboBox::from_id_salt("oms_case")
            .selected_text(form.only.map_or("All scenarios", Scenario::title))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut form.only, None, "All scenarios");
                for scenario in Scenario::ALL {
                    ui.selectable_value(&mut form.only, Some(scenario), scenario.title());
                }
            });
        form.preview(ui, &self.profiles);
        let mut command = None;
        ui.horizontal_wrapped(|ui| {
            for (label, hint, preflight) in [
                (
                    "Check setup",
                    "Sends one order, closes it, and shows the reason if the OMS refuses it.",
                    true,
                ),
                ("Run OMS regression", "Sends each selected scenario.", false),
            ] {
                if ui.button(label).on_hover_text(hint).clicked() {
                    command = Some(form.config(preflight).map(Command::Suite));
                }
            }
            if ui.button("Analyze DMA pair").clicked() {
                let pair = form.sessions();
                command = Some(pair.map(|(client, venue)| Command::DmaHistory { client, venue }));
            }
        });
        match command {
            Some(Ok(command)) => self.test_command(command),
            Some(Err(error)) => self.tests.notice = error.to_string(),
            None => {}
        }
    }
}
