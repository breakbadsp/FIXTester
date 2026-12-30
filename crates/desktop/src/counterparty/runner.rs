use super::{Results, Source, Tap, active, analyze, fuzz, input, live, oms, session_faults};
use crate::{
    Error, Result,
    dialect::recorded_rules,
    invalid,
    load::{LoadCoordinator, globals::load_book},
    logging,
    store::{SavedProfile, Store},
    transport::Sessions,
};
use fixreagent::{Profile, Recording, Scenario, Version};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    History {
        profile: i64,
        focus: Option<i64>,
    },
    DmaHistory {
        client: i64,
        venue: i64,
    },
    Observe {
        profile: i64,
    },
    Run {
        profile: i64,
        scenario: Scenario,
        target: String,
        reply_ms: u64,
    },
    RunAll {
        profile: i64,
        #[serde(default)]
        include_isolated: bool,
        target: String,
        reply_ms: u64,
    },
    Replay {
        generation: u64,
        custom_tags: Option<String>,
    },
    Baseline {
        generation: u64,
    },
    Suite(oms::Config),
    SessionFaults(session_faults::Config),
    Fuzz(fuzz::Config),
    Stop,
    Clear,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub busy: bool,
    pub message: String,
    pub generation: u64,
    pub active: Option<i64>,
    pub comparison: String,
}

#[derive(Debug, Default)]
struct State {
    status: Status,
    stop: bool,
    report: Option<Arc<Results>>,
    baseline: Option<fixreagent::Coverage>,
    suite: Option<Arc<oms::SuiteReport>>,
    faults: Option<Arc<session_faults::Report>>,
    fuzz: Option<Arc<fuzz::Report>>,
}

#[derive(Debug, Default, Clone)]
pub struct Lab {
    inner: Arc<Mutex<State>>,
    pub(crate) tap: Arc<Tap>,
}

fn profile(store: &Store, id: i64) -> Result<SavedProfile> {
    store
        .profiles()?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| invalid("Select a saved profile."))
}

impl Lab {
    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn status(&self) -> Status {
        self.state().status.clone()
    }
    pub fn report(&self) -> Option<Arc<Results>> {
        self.state().report.clone()
    }
    pub fn suite(&self) -> Option<Arc<oms::SuiteReport>> {
        self.state().suite.clone()
    }
    pub fn faults(&self) -> Option<Arc<session_faults::Report>> {
        self.state().faults.clone()
    }
    pub fn fuzz(&self) -> Option<Arc<fuzz::Report>> {
        self.state().fuzz.clone()
    }
    pub fn stop(&self) {
        self.state().stop = true;
    }
    pub(super) fn stopped(&self) -> bool {
        self.state().stop
    }
    pub(super) fn progress(&self, text: &str) {
        text.clone_into(&mut self.state().status.message);
    }
    pub(super) fn publish(&self, results: Results) {
        let mut s = self.state();
        if let Some(baseline) = &s.baseline {
            let current = results.scores();
            s.status.comparison = match baseline.differences(&current) {
                Ok(changes) if changes.is_empty() => {
                    "No scenario verdict changed from the baseline.".into()
                }
                Ok(changes) => changes
                    .iter()
                    .map(|&scenario| {
                        format!(
                            "{scenario:?} · {} → {}",
                            super::verdict(baseline.outcome(scenario)),
                            super::verdict(current.outcome(scenario))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(reason) => reason,
            };
        }
        s.report = Some(Arc::new(results));
        s.status.generation += 1;
    }
    pub(crate) fn available(&self, id: i64) -> Result<()> {
        if self.state().status.active == Some(id) {
            return Err(invalid("This profile is running a counterparty test."));
        }
        Ok(())
    }
    pub fn snapshot(&self) -> (u64, Option<Arc<Results>>) {
        let state = self.state();
        (state.status.generation, state.report.clone())
    }
    pub fn report_at(&self, generation: u64) -> Result<Arc<Results>> {
        let (current, r) = self.snapshot();
        if current != generation {
            return Err(invalid("The recording changed. Select it again."));
        }
        r.ok_or_else(|| invalid("No recording."))
    }
    pub fn save(&self, generation: u64) -> Result<Vec<u8>> {
        self.report_at(generation)?.export_recording()
    }
    pub fn import(&self, data: Vec<u8>, version: Version) -> Result<()> {
        self.start(Source::Import, None, move |_| {
            Ok((
                input::import(&data, version)?,
                Ok("Imported offline".into()),
            ))
        })
    }
    fn replay(&self, generation: u64, tags: Option<&str>) -> Result<()> {
        let report = self.report_at(generation)?;
        let tags = tags.unwrap_or(&report.custom_tags);
        let (profile, custom_tags) =
            agreed_profile(recorded_rules(&report.recording.header), tags)?;
        let secondary = match &report.secondary {
            Some((_, venue_rec)) => {
                let (vp, _) = agreed_profile(recorded_rules(&venue_rec.header), tags)?;
                Some((vp, venue_rec.clone()))
            }
            None => None,
        };
        self.spawn(
            None,
            "Replaying offline".into(),
            |_| {},
            move |lab| {
                if lab.status().generation != generation {
                    return Ok("The recording changed. Select it again.".into());
                }
                let result = match secondary {
                    None if report.faults => super::analyze_faults(
                        report.recording.clone(),
                        Source::Replay,
                        profile,
                        custom_tags,
                        report.extra_problems.clone(),
                    ),
                    Some((vp, venue_rec)) => super::analyze_pair_with(
                        report.recording.clone(),
                        venue_rec,
                        Source::Replay,
                        profile,
                        vp,
                        custom_tags,
                        report.extra_problems.clone(),
                        report.dma,
                    )
                    .map(|results| results.without_deliberate(report.deliberate.clone())),
                    None => super::analyze_with(
                        report.recording.clone(),
                        Source::Replay,
                        profile,
                        custom_tags,
                    ),
                };
                lab.publish(result?);
                Ok("Replayed offline".into())
            },
        )
    }

    fn baseline(&self, generation: u64) -> Result<()> {
        let mut s = self.state();
        if s.status.busy || s.status.generation != generation {
            return Err(invalid("Select a completed recording."));
        }
        s.baseline = Some(
            s.report
                .as_ref()
                .ok_or_else(|| invalid("No results."))?
                .scores(),
        );
        s.status.comparison =
            "Baseline set. Analyze another recording with the same profile and deadline.".into();
        Ok(())
    }

    fn start(
        &self,
        source: Source,
        active: Option<i64>,
        work: impl FnOnce(&Self) -> Result<(Recording, Result<String>)> + Send + 'static,
    ) -> Result<()> {
        let reset = |s: &mut State| {
            s.report = None;
            s.status.generation += 1;
            s.status.comparison.clear();
        };
        self.spawn(
            active,
            format!("{source:?} in progress"),
            reset,
            move |lab| {
                let (log, message) = work(lab)?;
                lab.publish(analyze(log, source)?);
                message
            },
        )
    }

    fn start_pair(
        &self,
        source: Source,
        work: impl FnOnce(&Self) -> Result<(Results, String)> + Send + 'static,
    ) -> Result<()> {
        let reset = |s: &mut State| {
            s.report = None;
            s.status.generation += 1;
            s.status.comparison.clear();
        };
        self.spawn(None, format!("{source:?} in progress"), reset, move |lab| {
            let (report, message) = work(lab)?;
            lab.publish(report);
            Ok(message)
        })
    }

    fn start_suite(
        &self,
        legs: oms::Legs,
        plan: oms::Plan,
        profiles: (Profile, Profile),
        agreed: String,
    ) -> Result<()> {
        let reset = |s: &mut State| {
            s.suite = None;
            s.report = None;
            s.status.generation += 1;
            s.status.comparison.clear();
        };
        self.spawn(None, "OMS regression starting".into(), reset, move |lab| {
            let output = oms::run_suite(lab, &legs, &plan);
            let mut message = output.report.summary();
            lab.state().suite = Some(Arc::new(output.report));
            if !output.client_rec.events.is_empty() || !output.venue_rec.events.is_empty() {
                match super::analyze_pair_with(
                    output.client_rec,
                    output.venue_rec,
                    Source::OmsSuite,
                    profiles.0,
                    profiles.1,
                    agreed,
                    output.problems,
                    None,
                ) {
                    Ok(results) => lab.publish(results.without_deliberate(output.deliberate)),
                    Err(e) => message = format!("{message} · Messages not analyzed · {e}"),
                }
            }
            Ok(message)
        })
    }

    fn start_faults(
        &self,
        saved: SavedProfile,
        config: session_faults::Config,
        options: session_faults::Options,
        scenarios: Vec<session_faults::Scenario>,
    ) -> Result<()> {
        let reset = |s: &mut State| {
            s.faults = None;
            s.report = None;
            s.status.generation += 1;
            s.status.comparison.clear();
        };
        let id = saved.id;
        self.spawn(
            Some(id),
            "Session faults starting".into(),
            reset,
            move |lab| {
                let output =
                    session_faults::drive::run_all(lab, &saved, &config, &options, &scenarios)?;
                let message = output.report.summary();
                lab.state().faults = Some(Arc::new(output.report));
                if output.recording.events.is_empty() {
                    return Ok(message);
                }
                let profile = recorded_rules(&output.recording.header);
                let problems = output.problems;
                match super::analyze_faults(
                    output.recording,
                    Source::SessionFaults,
                    profile,
                    String::new(),
                    problems,
                ) {
                    Ok(results) => {
                        lab.publish(results);
                        Ok(message)
                    }
                    Err(e) => Ok(format!("{message} · Messages not analyzed · {e}")),
                }
            },
        )
    }

    fn start_fuzz(
        &self,
        saved: SavedProfile,
        options: fuzz::Options,
        cases: Vec<fuzz::TestCase>,
    ) -> Result<()> {
        let reset = |s: &mut State| {
            s.fuzz = None;
            s.report = None;
            s.status.generation += 1;
            s.status.comparison.clear();
        };
        let id = saved.id;
        self.spawn(
            Some(id),
            "Negative & fuzz suite starting".into(),
            reset,
            move |lab| {
                let output = fuzz::drive::run_all(lab, &saved, &options, &cases)?;
                let message = output.report.summary();
                lab.state().fuzz = Some(Arc::new(output.report));
                if output.recording.events.is_empty() {
                    return Ok(message);
                }
                let profile = recorded_rules(&output.recording.header);
                let problems = output.problems;
                match super::analyze_faults(
                    output.recording,
                    Source::Fuzz,
                    profile,
                    String::new(),
                    problems,
                ) {
                    Ok(results) => {
                        lab.publish(results);
                        Ok(message)
                    }
                    Err(e) => Ok(format!("{message} · Messages not analyzed · {e}")),
                }
            },
        )
    }

    /// Runs one task on a background thread. `reset` runs under the state lock before the task
    /// can publish. The task returns the final status message.
    fn spawn(
        &self,
        active: Option<i64>,
        message: String,
        reset: impl FnOnce(&mut State),
        job: impl FnOnce(&Self) -> Result<String> + Send + 'static,
    ) -> Result<()> {
        let mut s = self.state();
        if s.status.busy {
            return Err(invalid("Stop the current counterparty task first."));
        }
        reset(&mut s);
        let lab = self.clone();
        let task = message.clone();
        std::thread::Builder::new()
            .name("counterparty".into())
            .spawn(move || {
                tracing::info!(target: logging::CONFORMANCE, "{task}");
                let message = match job(&lab) {
                    Ok(message) => {
                        tracing::info!(target: logging::CONFORMANCE, "Finished");
                        message
                    }
                    Err(error) => {
                        log_failure(&error);
                        format!("Test error · {error}")
                    }
                };
                let mut state = lab.state();
                state.status.busy = false;
                state.status.active = None;
                state.status.message = message;
            })?;
        s.stop = false;
        s.status.busy = true;
        s.status.active = active;
        s.status.message = message;
        Ok(())
    }
}

/// The reason for `Invalid` can quote a recorded message, so only the page shows it.
fn log_failure(error: &Error) {
    match error {
        Error::Invalid(_) => {
            tracing::error!(target: logging::CONFORMANCE, "Failed; the FIX Conformance page shows the reason");
        }
        error => tracing::error!(target: logging::CONFORMANCE, "Failed: {error}"),
    }
}

/// The dictionary of the session plus what both sides agreed: `9001` allows a custom
/// tag, `447=N` allows one more value of a standard field.
fn agreed_profile(mut profile: Profile, list: &str) -> Result<(Profile, String)> {
    let version = profile.version();
    let mut tags = BTreeSet::new();
    let mut values = BTreeSet::new();
    for item in list.split(',').map(str::trim) {
        if list.trim().is_empty() {
            break;
        }
        let (tag, value) = item
            .split_once('=')
            .map_or((item, None), |(t, v)| (t.trim(), Some(v.trim())));
        let number = tag
            .parse::<u32>()
            .ok()
            .filter(|_| tag.bytes().all(|b| b.is_ascii_digit()) && value != Some(""))
            .ok_or_else(|| {
                invalid("Enter comma-separated custom tags or agreed values, e.g. 9001, 447=N.")
            })?;
        let Some(value) = value else {
            if let Some(def) = profile.field(number) {
                return Err(invalid(format!(
                    "{} ({number}) is a standard field. Enter the agreed value, e.g. 447=N.",
                    def.name
                )));
            }
            tags.insert(number);
            continue;
        };
        // MsgType (35) selects a message layout, so a value alone cannot define it.
        if number == 35 || profile.field(number).is_none_or(|d| d.values.is_empty()) {
            return Err(invalid(format!(
                "Tag {number} has no value list to extend in {}.",
                version.begin_string()
            )));
        }
        values.insert((number, value.to_owned()));
    }
    if !values.is_empty() {
        profile = profile
            .derive(|dictionary| {
                for (tag, value) in &values {
                    if let Some(def) = dictionary.fields.get_mut(tag) {
                        def.values
                            .entry(value.clone())
                            .or_insert_with(|| "Agreed value".into());
                    }
                }
            })
            .map_err(invalid)?;
    }
    let profile = profile
        .with_custom_tags(&tags.iter().copied().collect::<Vec<_>>())
        .map_err(invalid)?;
    let shown = tags
        .iter()
        .map(u32::to_string)
        .chain(values.iter().map(|(tag, value)| format!("{tag}={value}")))
        .collect::<Vec<_>>()
        .join(", ");
    Ok((profile, shown))
}

impl Store {
    pub fn preview_test(
        &self,
        id: i64,
        scenario: Scenario,
        reply_ms: u64,
    ) -> Result<active::Preview> {
        active::preview(self, &profile(self, id)?, scenario, reply_ms)
    }
    pub fn preview_all(
        &self,
        id: i64,
        include_isolated: bool,
        reply_ms: u64,
    ) -> Result<active::Preview> {
        active::preview_all(self, &profile(self, id)?, include_isolated, reply_ms)
    }
    pub fn preview_faults(
        &self,
        config: &session_faults::Config,
    ) -> Result<session_faults::Preview> {
        session_faults::preview(self, &profile(self, config.profile)?, config)
    }
    pub fn preview_fuzz(&self, config: &fuzz::Config) -> Result<fuzz::Preview> {
        fuzz::preview(self, &profile(self, config.profile)?, config)
    }
    fn fuzz(
        &self,
        sessions: &Sessions,
        load: &LoadCoordinator,
        config: &fuzz::Config,
    ) -> Result<()> {
        let saved = profile(self, config.profile)?;
        sessions.require_stopped(saved.id)?;
        if load.uses_profile(saved.id) {
            return Err(invalid("Stop the load test first."));
        }
        if !config.target.is_empty() && fuzz::preview(self, &saved, config)?.target != config.target
        {
            return Err(invalid("Profile changed. Preview the test again."));
        }
        let options = config.options(&saved)?;
        let cases = fuzz::build_plan(&options)?;
        self.lab.start_fuzz(saved, options, cases)
    }
    fn session_faults(
        &self,
        sessions: &Sessions,
        load: &LoadCoordinator,
        config: session_faults::Config,
    ) -> Result<()> {
        let saved = profile(self, config.profile)?;
        sessions.require_stopped(saved.id)?;
        if load.uses_profile(saved.id) {
            return Err(invalid("Stop the load test first."));
        }
        if session_faults::preview(self, &saved, &config)?.target != config.target {
            return Err(invalid("Profile changed. Preview the test again."));
        }
        let options = config.options(&saved)?;
        let scenarios = config.scenarios(options.side)?;
        self.lab.start_faults(saved, config, options, scenarios)
    }
    fn suite(&self, sessions: &Sessions, config: &oms::Config) -> Result<()> {
        if config.client == config.venue {
            return Err(invalid("Choose two different sessions."));
        }
        let client = profile(self, config.client)?;
        let venue = profile(self, config.venue)?;
        let plan = config.plan(&client, &venue, |label| {
            Ok(load_book(self)?.group(label).cloned())
        })?;
        let (client_rules, client_tags) =
            agreed_profile(client.profile.dialect().rules(), &plan.allowed[0])?;
        let (venue_rules, venue_tags) =
            agreed_profile(venue.profile.dialect().rules(), &plan.allowed[1])?;
        let agreed: BTreeSet<_> = [&client_tags, &venue_tags]
            .into_iter()
            .flat_map(|list| list.split(", "))
            .filter(|item| !item.is_empty())
            .collect();
        let agreed = agreed.into_iter().collect::<Vec<_>>().join(", ");
        if sessions.is_automated(venue.id) {
            return Err(invalid(
                "Restart the venue session without execution automation. The suite sends each venue reply.",
            ));
        }
        let legs = oms::Legs {
            client: (client, sessions.handle(config.client)?),
            venue: (venue, sessions.handle(config.venue)?),
        };
        self.lab
            .start_suite(legs, plan, (client_rules, venue_rules), agreed)
    }

    #[allow(clippy::too_many_lines)] // One arm for each command.
    pub fn counterparty(
        &self,
        sessions: &Sessions,
        load: &LoadCoordinator,
        command: Command,
    ) -> Result<()> {
        let lab = &self.lab;
        match command {
            Command::History { profile: id, focus } => {
                let saved = profile(self, id)?;
                let open = self.connector();
                lab.start(Source::History, None, move |_| {
                    Ok((
                        input::history(&open()?, &saved, focus)?,
                        Ok("Saved history · offline".into()),
                    ))
                })
            }
            Command::DmaHistory { client, venue } => {
                if client == venue {
                    return Err(invalid("Choose two different sessions."));
                }
                let client_saved = profile(self, client)?;
                let venue_saved = profile(self, venue)?;
                // The pairing reads the standard order fields.
                client_saved.profile.dialect().require_standard_orders()?;
                venue_saved.profile.dialect().require_standard_orders()?;
                let open = self.connector();
                lab.start_pair(Source::DmaHistory, move |_| {
                    let (client_rec, venue_rec, cut) =
                        input::history_pair(&open()?, &client_saved, &venue_saved)?;
                    let results = super::analyze_pair(
                        client_rec,
                        venue_rec,
                        Source::DmaHistory,
                        vec![],
                        Some(super::dma::Scope {
                            client: client_saved.profile.version,
                            venue: venue_saved.profile.version,
                            cut,
                        }),
                    )?;
                    Ok((results, "Saved DMA history · offline".into()))
                })
            }
            Command::Observe { profile: id } => {
                let saved = profile(self, id)?;
                if !sessions.is_running(id) {
                    return Err(invalid("Start this session in Workstation first."));
                }
                lab.start(Source::Live, None, move |lab| {
                    let (log, message) = live::observe(lab, &saved);
                    Ok((log, Ok(message)))
                })
            }
            Command::Run {
                profile: id,
                scenario,
                target,
                reply_ms,
            } => {
                let saved = profile(self, id)?;
                sessions.require_stopped(id)?;
                if load.uses_profile(id) {
                    return Err(invalid("Stop the load test first."));
                }
                if active::preview(self, &saved, scenario, reply_ms)?.target != target {
                    return Err(invalid("Profile changed. Preview the test again."));
                }
                lab.start(Source::Active, Some(id), move |lab| {
                    active::run(lab, &saved, scenario, reply_ms)
                        .map(|(log, end)| (log, end.map(|end| end.text)))
                })
            }
            Command::RunAll {
                profile: id,
                include_isolated,
                target,
                reply_ms,
            } => {
                let saved = profile(self, id)?;
                sessions.require_stopped(id)?;
                if load.uses_profile(id) {
                    return Err(invalid("Stop the load test first."));
                }
                if active::preview_all(self, &saved, include_isolated, reply_ms)?.target != target {
                    return Err(invalid("Profile changed. Preview the test again."));
                }
                lab.start(Source::Active, Some(id), move |lab| {
                    active::run_all(lab, &saved, include_isolated, reply_ms)
                        .map(|(log, message)| (log, Ok(message)))
                })
            }
            Command::Replay {
                generation,
                custom_tags,
            } => lab.replay(generation, custom_tags.as_deref()),
            Command::Baseline { generation } => lab.baseline(generation),
            Command::Suite(config) => self.suite(sessions, &config),
            Command::SessionFaults(config) => self.session_faults(sessions, load, config),
            Command::Fuzz(config) => self.fuzz(sessions, load, &config),
            Command::Stop => {
                lab.stop();
                Ok(())
            }
            Command::Clear => {
                let mut s = lab.state();
                if s.status.busy {
                    return Err(invalid("Stop the current task first."));
                }
                s.report = None;
                s.faults = None;
                s.fuzz = None;
                s.status.generation += 1;
                s.status.message.clear();
                s.baseline = None;
                s.status.comparison.clear();
                Ok(())
            }
        }
    }
}
