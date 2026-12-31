//! Runs the suite on two live Workstation sessions.
mod outage;

use super::mix::{self, Mix, ORDERS_MAX, Rng};
use super::profile::{self, Layer};
use super::{Break, Difference, Leg, Msg, Options, Outage, Run, Scenario, Verdict};
use crate::counterparty::agreements::Agreements;
use crate::counterparty::live::Captured;
use crate::counterparty::{Area, Direction, Hit, Lab, Problem, Severity, input};
use crate::load::LoadGlobals;
use crate::model::Application;
use crate::store::SavedProfile;
use crate::transport::Handle;
use crate::{Result, invalid};
use fix_dict::Version;
use fix_session::Role;
use fixreagent::{ConnectionId, Event, EventId, EventKind, Flow, Recording};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The operator's suite settings. With a test profile, a blank value comes from the profile.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub client: i64,
    pub venue: i64,
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub qty: u64,
    #[serde(default)]
    pub price: String,
    /// `Tag=Value` pairs separated by `;` or new lines, added to each client request.
    #[serde(default)]
    pub extra: String,
    #[serde(default)]
    pub reply_ms: u64,
    /// One scenario, or all of them.
    #[serde(default)]
    pub only: Option<Scenario>,
    /// The label of a saved test profile, or a whole profile.
    #[serde(default)]
    pub profile: Option<serde_json::Value>,
    /// Send one order to check the setup, and stop.
    #[serde(default)]
    pub preflight: bool,
    /// Run this many scenarios at the same time. Blank or 1 runs one after the other.
    #[serde(default)]
    pub together: Option<usize>,
    /// Repeats the mix of an earlier run. Without it, each run has a new one.
    #[serde(default)]
    pub seed: Option<u32>,
    /// Tests lost connections or an OMS restart with open orders, in place of the scenarios.
    #[serde(default)]
    pub outage: Option<Outage>,
    /// How long the OMS has to log on again after an outage. Blank for 60 s.
    #[serde(default)]
    pub reconnect_ms: u64,
}

/// What one result is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum CaseId {
    Scenario(Scenario),
    Outage(Break),
}

impl PartialEq<Scenario> for CaseId {
    fn eq(&self, other: &Scenario) -> bool {
        *self == Self::Scenario(*other)
    }
}

impl CaseId {
    /// FIXTester sends wrong messages on purpose.
    pub fn is_faulty(self) -> bool {
        matches!(self, Self::Scenario(scenario) if scenario.is_faulty())
    }

    fn title(self) -> &'static str {
        match self {
            Self::Scenario(scenario) => scenario.title(),
            Self::Outage(kind) => kind.title(),
        }
    }
}

/// Scenarios that ran at the same time. The seed gives the same mix again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mixed {
    pub together: usize,
    pub seed: u32,
}

impl std::fmt::Display for Mixed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} orders at a time, seed {}", self.together, self.seed)
    }
}

/// A checked run: the options of each scenario, or why it does not run.
#[derive(Debug)]
pub(crate) struct Plan {
    cases: Vec<(Scenario, std::result::Result<Options, String>)>,
    versions: [Version; 2],
    preflight: bool,
    mixed: Option<Mixed>,
    outage: Option<outage::Outages>,
    /// The agreed tags and values of the client and the venue leg.
    pub(in crate::counterparty) agreed: Agreements,
}

impl Plan {
    /// The longest time that one step of the run can wait for the OMS.
    pub fn longest_wait_ms(&self) -> u64 {
        let options = self
            .cases
            .iter()
            .filter_map(|(_, options)| options.as_ref().ok());
        let longest = options
            .map(|options| options.reply_ms.max(options.people_ms.unwrap_or_default()))
            .max()
            .unwrap_or_default();
        // An order can wait for its turn behind each other one.
        let orders = self.mixed.map_or(1, |mixed| mixed.together as u64);
        let outage = self.outage.as_ref().map_or(0, |outage| {
            let limits = outage.limits();
            let options = outage.options.as_ref();
            let reply = options.map_or(0, |o| o.reply_ms.max(o.people_ms.unwrap_or_default()));
            limits.reconnect_ms + limits.restart_ms + reply
        });
        longest.saturating_mul(orders).max(outage)
    }
}

impl Config {
    /// Build the setup order without touching the sessions or allocating live IDs.
    pub fn setup_preview(mut self, client: &SavedProfile, venue: &SavedProfile) -> Result<String> {
        self.preflight = true;
        let plan = self.plan(client, venue, |_| Ok(None))?;
        let Some((scenario, options)) = plan.cases.first() else {
            return Err(invalid("Select a scenario."));
        };
        let options = options
            .as_ref()
            .map_err(|why| invalid(format!("{} · {why}", scenario.title())))?;
        let mut run = Run::preflight(options, *scenario, 0);
        let order = run
            .poll(0)
            .into_iter()
            .next()
            .ok_or_else(|| invalid("No setup order."))?;
        let message = Application::scripted(options.client, order.kind, order.fields)?;
        let mut text = format!("35={}|", order.kind);
        for (tag, value) in message.fields {
            let value = match tag {
                11 => "<generated>",
                60 => "<send time>",
                _ => &value,
            };
            let _ = write!(text, "{tag}={value}|");
        }
        if !plan.agreed.redundant.is_empty() {
            let _ = write!(
                text,
                "\nAlready defined in FIX: {}. Remove these bare numbers from Allowed tags and values or use a message exception such as D:109.",
                plan.agreed.redundant.join(", ")
            );
        }
        Ok(text)
    }

    /// The test profile of the run, with the operator's own symbol on top.
    fn group(
        &self,
        saved: impl FnOnce(&str) -> Result<Option<LoadGlobals>>,
    ) -> Result<LoadGlobals> {
        // Only a profile can give a default. Without one, a forgotten side must not become Buy.
        let blank = [
            ("symbol", self.symbol.trim().is_empty()),
            ("side", self.side.trim().is_empty()),
            ("qty", self.qty == 0),
            ("price", self.price.trim().is_empty()),
            ("reply_ms", self.reply_ms == 0),
        ];
        if self.profile.is_none()
            && let Some((name, _)) = blank.into_iter().find(|(_, blank)| *blank)
        {
            return Err(invalid(format!(
                "Without a test profile, the suite is missing field `{name}`, or it is blank or 0."
            )));
        }
        let mut group = match &self.profile {
            None => LoadGlobals::default(),
            Some(serde_json::Value::String(label)) => saved(label)?
                .ok_or_else(|| invalid(format!("There is no test profile {label:?}.")))?,
            Some(value) => LoadGlobals::from_value(value.clone())?,
        };
        // Saving validates the entire profile. A run resolves only its selected scenarios.
        if !self.symbol.trim().is_empty() {
            let suite = group.suite.get_or_insert_default();
            self.symbol.clone_into(&mut suite.system.normal);
        }
        Ok(group)
    }

    fn mixed(&self, utc_ms: u64) -> Result<Option<Mixed>> {
        if self.preflight {
            return Ok(None);
        }
        let together = self.together.unwrap_or(1);
        if together > ORDERS_MAX || together == 0 {
            return Err(invalid(format!(
                "Run 1 to {ORDERS_MAX} orders at the same time."
            )));
        }
        if together == 1 {
            return if self.seed.is_some() {
                Err(invalid(
                    "A seed needs 2 or more orders at the same time. One order has nothing to mix.",
                ))
            } else {
                Ok(None)
            };
        }
        // The low bits of the clock differ between runs.
        #[allow(clippy::cast_possible_truncation)]
        let seed = self.seed.unwrap_or(utc_ms as u32);
        Ok(Some(Mixed { together, seed }))
    }

    fn outages(
        &self,
        group: &LoadGlobals,
        direct: &Layer,
        session: &profile::Session,
    ) -> Result<Option<outage::Outages>> {
        let Some(which) = self.outage.filter(|_| !self.preflight) else {
            return Ok(None);
        };
        if self.only.is_some() || self.together.unwrap_or(1) != 1 {
            return Err(invalid(
                "An outage test has its own orders. Run it without a chosen scenario and without several orders at the same time.",
            ));
        }
        let command = match which {
            Outage::RestartCommand => {
                let command = group.restart_command();
                if command.is_empty() {
                    return Err(invalid(
                        "Enter the restart command in the test profile, or restart the OMS yourself.",
                    ));
                }
                Some(command.to_owned())
            }
            _ => None,
        };
        if self.reconnect_ms > outage::RECONNECT_MS_MAX {
            return Err(invalid("Enter a reconnect time of up to 1 hour."));
        }
        // A plain order, as in the setup check.
        let options = profile::resolve(group, direct, Scenario::NewAck, session)?;
        mix::check(options.iter())?;
        Ok(Some(outage::Outages {
            which,
            options,
            command,
            reconnect_ms: match self.reconnect_ms {
                0 => outage::RECONNECT_MS,
                ms => ms,
            },
        }))
    }

    /// The scenarios of the run, in order.
    fn scenarios(&self, mixed: Option<Mixed>) -> Vec<Scenario> {
        match (self.only, mixed) {
            (Some(scenario), Some(mixed)) if !mix::runs_alone(scenario) => {
                vec![scenario; mixed.together]
            }
            (Some(scenario), _) => vec![scenario],
            (None, _) if self.preflight => vec![Scenario::NewAck],
            (None, _) if self.outage.is_some() => Vec::new(),
            (None, _) => Scenario::ALL.to_vec(),
        }
    }

    fn direct(&self) -> Layer {
        let number = |value: u64| {
            if value == 0 {
                String::new()
            } else {
                value.to_string()
            }
        };
        Layer {
            side: self.side.clone(),
            qty: number(self.qty),
            price: self.price.clone(),
            reply_ms: number(self.reply_ms),
            client_tags: self.extra.clone(),
            ..Layer::default()
        }
    }

    pub(crate) fn plan(
        &self,
        client: &SavedProfile,
        venue: &SavedProfile,
        saved: impl FnOnce(&str) -> Result<Option<LoadGlobals>>,
    ) -> Result<Plan> {
        if client.profile.role != Role::Initiator {
            return Err(invalid("Choose an initiator session for the client leg."));
        }
        if venue.profile.role != Role::Acceptor {
            return Err(invalid("Choose an acceptor session for the venue leg."));
        }
        client.profile.dialect().require_standard_orders()?;
        venue.profile.dialect().require_standard_orders()?;
        let group = self.group(saved)?;
        let direct = self.direct();
        let utc_ms = crate::model::now().0;
        let versions = [client.profile.version, venue.profile.version];
        let session = profile::Session {
            preflight: self.preflight,
            client: versions[0],
            venue: versions[1],
            prefix: format!("FT{utc_ms:x}"),
            utc_ms,
        };
        let mixed = self.mixed(utc_ms)?;
        let outage = self.outages(&group, &direct, &session)?;
        let scenarios = self.scenarios(mixed);
        let cases = scenarios
            .into_iter()
            .map(|scenario| {
                if scenario.requires_fix43() && versions.contains(&Version::Fix42) {
                    let reason = "Requires FIX.4.3 or FIX.4.4 on both legs.".to_owned();
                    return Ok((scenario, Err(reason)));
                }
                profile::resolve(&group, &direct, scenario, &session)
                    .map(|options| (scenario, options))
                    .map_err(|e| {
                        if self.profile.is_some() {
                            invalid(format!("{} · {e}", scenario.title()))
                        } else {
                            e
                        }
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        if mixed.is_some() {
            let runnable = cases
                .iter()
                .filter_map(|(_, options)| options.as_ref().ok());
            mix::check(runnable)?;
        }
        let profiles = [
            client.profile.dialect().rules(),
            venue.profile.dialect().rules(),
        ];
        let list = group
            .suite
            .as_ref()
            .map_or("", |s| s.system.allowed.as_str());
        let mut agreed = Agreements::for_suite(list, &profiles)?;
        let selected = cases
            .iter()
            .filter_map(|(_, options)| options.as_ref().ok())
            .chain(outage.iter().flat_map(|o| o.options.iter()));
        agreed.infer(selected.flat_map(profile::extensions), &profiles);
        Ok(Plan {
            cases,
            versions,
            mixed,
            outage,
            preflight: self.preflight,
            agreed,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Pass,
    Fail,
    /// The suite could not finish the scenario, for example because a session stopped.
    Inconclusive,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub leg: Leg,
    pub sent: bool,
    pub ms: u64,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioResult {
    pub scenario: CaseId,
    /// 1 for the first run of a scenario. A mix of one scenario runs it several times.
    pub copy: usize,
    pub title: &'static str,
    pub outcome: Outcome,
    pub reason: String,
    pub notes: Vec<String>,
    /// Fields that the OMS changed where FIX allows it. Expected values can settle them.
    pub differences: Vec<Difference>,
    pub transcript: Vec<Line>,
}

impl ScenarioResult {
    /// Takes the verdict. `stopped` says why the run ended before the scenario was over.
    fn settle(&mut self, verdict: Verdict, stopped: Option<&str>) {
        (self.outcome, self.reason) = match stopped {
            Some(reason) => (Outcome::Inconclusive, reason.to_owned()),
            None if verdict.pass => (Outcome::Pass, verdict.reason),
            None if verdict.declined => (Outcome::Inconclusive, verdict.reason),
            None => (Outcome::Fail, verdict.reason),
        };
        self.notes = verdict.notes;
        self.differences = verdict.differences;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteReport {
    pub client: String,
    pub venue: String,
    pub client_version: &'static str,
    pub venue_version: &'static str,
    /// The run sent one order to check the setup.
    pub preflight: bool,
    /// The run kept several orders open at the same time.
    pub mixed: Option<Mixed>,
    /// The run tested outages, not the scenarios.
    pub outage: bool,
    /// Why the run ended before its last scenario finished, if it did.
    pub halted: Option<String>,
    pub results: Vec<ScenarioResult>,
}

impl SuiteReport {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn summary(&self) -> String {
        if self.preflight
            && let Some(result) = self.results.first()
        {
            let verdict = match result.outcome {
                Outcome::Pass => "ready. The OMS took the order and relayed each reply.",
                _ => result.reason.as_str(),
            };
            return format!("Setup check · {verdict}");
        }
        let mixed = self.mixed.map_or_default(|mixed| format!(" · {mixed}"));
        let name = if self.outage {
            "OMS outage test"
        } else {
            "OMS regression"
        };
        format!(
            "{name}{mixed} · {} passed · {} failed · {} inconclusive · {} skipped",
            self.count(Outcome::Pass),
            self.count(Outcome::Fail),
            self.count(Outcome::Inconclusive),
            self.count(Outcome::Skipped),
        )
    }
}

pub(crate) struct Legs {
    pub client: (SavedProfile, Handle),
    pub venue: (SavedProfile, Handle),
}

/// The ClOrdIDs on each leg. A failed scenario can leave its order open in the OMS, which can
/// still send messages about it. They must not count against a later scenario.
#[derive(Default)]
struct OrderIds {
    current: [HashSet<String>; 2],
    earlier: [HashSet<String>; 2],
    late: usize,
}

impl OrderIds {
    fn is_late(&mut self, leg: Leg, msg: &Msg, sent: bool) -> bool {
        // A new order with an old ID is a fault of this scenario, not a late message.
        let tags: &[u32] = match msg.kind.as_str() {
            "D" | "AB" => &[],
            "F" | "G" | "AC" => &[41],
            "j" => &[379],
            _ => &[11],
        };
        let earlier = &self.earlier[leg.index()];
        let late = !sent
            && tags
                .iter()
                .any(|&tag| msg.get(tag).is_some_and(|id| earlier.contains(id)));
        if let Some(id) = msg.get(11) {
            let ids = if late {
                &mut self.earlier
            } else {
                &mut self.current
            };
            ids[leg.index()].insert(id.to_owned());
        }
        self.late += usize::from(late);
        late
    }

    fn finish(&mut self) {
        for (earlier, current) in self.earlier.iter_mut().zip(&mut self.current) {
            earlier.extend(current.drain());
        }
    }
}

pub(crate) struct SuiteOutput {
    pub report: SuiteReport,
    pub client_rec: Recording,
    pub venue_rec: Recording,
    pub problems: Vec<Problem>,
    /// The messages of the scenarios in which FIXTester is wrong on purpose.
    pub deliberate: BTreeSet<u64>,
}

struct CaptureLog {
    suite_start: Instant,
    next_id: u64,
    client_id: i64,
    client_rec: Recording,
    venue_rec: Recording,
}

impl CaptureLog {
    fn new(client: &SavedProfile, venue: &SavedProfile, reply_ms: u64) -> Self {
        let mut client_rec = input::empty(client);
        let mut venue_rec = input::empty(venue);
        client_rec.header.policy.reply_ms = reply_ms;
        venue_rec.header.policy.reply_ms = reply_ms;
        Self {
            suite_start: Instant::now(),
            next_id: 1,
            client_id: client.id,
            client_rec,
            venue_rec,
        }
    }

    fn record(
        &mut self,
        at: Instant,
        profile_id: i64,
        connection: ConnectionId,
        kind: EventKind,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let ms = u64::try_from(at.saturating_duration_since(self.suite_start).as_millis())
            .unwrap_or(u64::MAX);
        let (rec, session) = if profile_id == self.client_id {
            (&mut self.client_rec, format!("oms/client/{profile_id}"))
        } else {
            (&mut self.venue_rec, format!("oms/venue/{profile_id}"))
        };
        rec.header.end_ms = ms.max(rec.header.end_ms);
        rec.events.push(Event {
            id: EventId(id),
            session,
            connection,
            elapsed_ms: rec.header.end_ms,
            kind,
        });
        id
    }
}

/// What one scenario of a round leaves for its result.
#[derive(Default)]
struct Trace {
    transcript: Vec<Line>,
    events: Vec<u64>,
    received: Vec<(u64, Msg)>,
}

impl Plan {
    /// Which cases run at the same time. A case that does not run is in no round.
    fn rounds(&self) -> Vec<Vec<usize>> {
        let runs = |index: &usize| self.cases[*index].1.is_ok();
        let all = (0..self.cases.len()).filter(runs);
        let Some(mixed) = self.mixed else {
            return all.map(|index| vec![index]).collect();
        };
        let (single, shared): (Vec<_>, Vec<_>) =
            all.partition(|&index| mix::runs_alone(self.cases[index].0));
        let mut rounds = mix::rounds(shared, mixed.together, mixed.seed);
        rounds.extend(single.into_iter().map(|index| vec![index]));
        rounds
    }

    fn mix<'a>(
        &self,
        round: usize,
        rounds: usize,
        cases: &[usize],
        options: &'a [Options],
    ) -> Mix<'a> {
        let mut runs: Vec<_> = cases
            .iter()
            .zip(options)
            .map(|(&index, options)| {
                let scenario = self.cases[index].0;
                if self.preflight {
                    Run::preflight(options, scenario, index)
                } else {
                    Run::new(options, scenario, index)
                }
            })
            .collect();
        match self.mixed {
            Some(mixed) if !mix::judges_itself(self.cases[cases[0]].0) => {
                let place = format!("Round {} of {rounds}, seed {}.", round + 1, mixed.seed);
                Mix::new(runs, &mut Rng::new(mixed.seed, round + 1), place)
            }
            _ => Mix::alone(runs.remove(0)),
        }
    }

    /// The options of a round.
    fn options(&self, cases: &[usize]) -> Vec<Options> {
        let mut options: Vec<_> = cases
            .iter()
            .filter_map(|&index| self.cases[index].1.as_ref().ok().cloned())
            .collect();
        if self.mixed.is_some() {
            mix::own_quantities(&mut options);
        }
        options
    }

    fn progress(&self, round: usize, rounds: usize, first: usize) -> String {
        match self.mixed {
            None => format!(
                "OMS regression · {}/{} · {}",
                first + 1,
                self.cases.len(),
                self.cases[first].0.title()
            ),
            Some(mixed) => format!("OMS regression · {mixed} · round {}/{rounds}", round + 1),
        }
    }

    /// The report before the first scenario runs.
    fn report(&self, client: &SavedProfile, venue: &SavedProfile) -> SuiteReport {
        SuiteReport {
            client: client.profile.name.clone(),
            venue: venue.profile.name.clone(),
            client_version: self.versions[0].begin_string(),
            venue_version: self.versions[1].begin_string(),
            preflight: self.preflight,
            mixed: self.mixed,
            outage: self.outage.is_some(),
            halted: None,
            results: self.results(),
        }
    }

    /// One result for each case, before it runs.
    fn results(&self) -> Vec<ScenarioResult> {
        let scenarios = self.cases.iter();
        let scenarios = scenarios.map(|(one, options)| (CaseId::Scenario(*one), options));
        let breaks = self.outage.iter().flat_map(|outages| {
            let breaks = outages.which.breaks().iter();
            breaks.map(|kind| (CaseId::Outage(*kind), &outages.options))
        });
        let mut results: Vec<ScenarioResult> = Vec::with_capacity(self.cases.len());
        for (scenario, options) in scenarios.chain(breaks) {
            let copy = 1 + results.iter().filter(|r| r.scenario == scenario).count();
            results.push(ScenarioResult {
                scenario,
                copy,
                title: scenario.title(),
                outcome: Outcome::Skipped,
                reason: options.as_ref().err().cloned().unwrap_or_default(),
                notes: Vec::new(),
                differences: Vec::new(),
                transcript: Vec::new(),
            });
        }
        results
    }
}

pub(crate) fn run_suite(lab: &Lab, legs: &Legs, plan: &Plan) -> SuiteOutput {
    match &plan.outage {
        Some(outages) => outage::run(lab, legs, plan, outages),
        None => run_scenarios(lab, legs, plan),
    }
}

fn run_scenarios(lab: &Lab, legs: &Legs, plan: &Plan) -> SuiteOutput {
    let client = &legs.client.0;
    let venue = &legs.venue.0;
    let mut report = plan.report(client, venue);
    let deadlines = plan.cases.iter().filter_map(|(_, options)| {
        let options = options.as_ref().ok()?;
        Some(options.reply_ms)
    });
    let mut capture = CaptureLog::new(client, venue, deadlines.max().unwrap_or_default());
    let mut problems = Vec::new();
    let mut deliberate = BTreeSet::new();
    let mut fields = BTreeMap::new();
    let rx = lab.tap.attach([client.id, venue.id]);
    let mut halted: Option<String> = None;
    let mut ids = OrderIds::default();
    let rounds = plan.rounds();
    for (at, cases) in rounds.iter().enumerate() {
        if let Some(reason) = &halted {
            for &index in cases {
                reason.clone_into(&mut report.results[index].reason);
            }
            continue;
        }
        lab.progress(&plan.progress(at, rounds.len(), cases[0]));
        let options = plan.options(cases);
        let mut mix = plan.mix(at, rounds.len(), cases, &options);
        let mut traces: Vec<Trace> = cases.iter().map(|_| Trace::default()).collect();
        let stopped = drive(
            lab,
            legs,
            plan.versions,
            &rx,
            &mut mix,
            &mut traces,
            &mut capture,
            &mut ids,
        );
        ids.finish();
        for (slot, (&index, trace)) in cases.iter().zip(traces).enumerate() {
            let result = &mut report.results[index];
            result.transcript = trace.transcript;
            result.settle(mix.verdict(slot), stopped.as_deref());
            let late = std::mem::take(&mut ids.late);
            if late > 0 {
                result.notes.push(format!(
                    "Ignored {late} late message(s) of earlier scenarios."
                ));
            }
            problems.extend(result_problem(result, &trace.events));
            if result.scenario.is_faulty() {
                deliberate.extend(&trace.events);
            }
            for difference in &result.differences {
                field_problem(&mut fields, difference, &trace.received);
            }
        }
        if let Some(reason) = stopped {
            halted = Some(format!("Not run. {reason}"));
            report.halted = Some(reason);
        }
    }
    lab.tap.detach();
    problems.extend(fields.into_values());
    SuiteOutput {
        report,
        client_rec: capture.client_rec,
        venue_rec: capture.venue_rec,
        problems,
        deliberate,
    }
}

fn result_problem(result: &ScenarioResult, event_ids: &[u64]) -> Option<Problem> {
    if result.outcome == Outcome::Pass && !result.notes.is_empty() && !event_ids.is_empty() {
        return Some(note_problem(result, event_ids));
    }
    scenario_problem(result, event_ids)
}

fn scenario_problem(result: &ScenarioResult, event_ids: &[u64]) -> Option<Problem> {
    let severity = match result.outcome {
        Outcome::Fail => Severity::MustFix,
        Outcome::Inconclusive => Severity::CouldNotCheck,
        Outcome::Pass | Outcome::Skipped => return None,
    };
    if event_ids.is_empty() {
        return None;
    }
    let slug = serde_json::to_value(result.scenario)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{:?}", result.scenario));
    let hits = event_ids
        .iter()
        .map(|&id| Hit {
            id,
            observed: result.reason.clone(),
        })
        .collect();
    Some(Problem {
        severity,
        fix_first: false,
        area: Area::Scenario,
        direction: Direction::Received,
        rule: format!("oms.{slug}"),
        tag: None,
        kind: String::new(),
        message: "OMS regression".into(),
        public: false,
        title: format!(
            "OMS regression · {} {}",
            result.title,
            if severity == Severity::MustFix {
                "failed"
            } else {
                "inconclusive"
            }
        ),
        what: "The scenario did not finish as its script requires. The result table gives the reason."
            .into(),
        why: "The OMS did not forward the client request or relay the venue reply with matching FIX order state.".into(),
        fix: "Inspect the client and venue messages below with Compare to locate the dropped, duplicated, or altered field.".into(),
        expected: "Each request and reply relayed once with matching ClOrdID chain and order state.".into(),
        hits,
    })
}

fn note_problem(result: &ScenarioResult, event_ids: &[u64]) -> Problem {
    let slug = serde_json::to_value(result.scenario)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{:?}", result.scenario));
    let text = result.notes.join(" · ");
    Problem {
        severity: Severity::Note,
        fix_first: false,
        area: Area::Scenario,
        direction: Direction::Received,
        rule: format!("oms.{slug}.note"),
        tag: Some(150),
        kind: "8".into(),
        message: "ExecutionReport (35=8)".into(),
        public: false,
        title: format!("OMS regression note · {}", result.title),
        what: "The OMS did more than relay. Each step still had the right result.".into(),
        why: "The OMS sent or answered a message itself. FIX allows this, but the client sees it."
            .into(),
        fix: "Check that this matches your client specification.".into(),
        expected: "Venue replies relayed once.".into(),
        hits: vec![Hit {
            id: event_ids[0],
            observed: text,
        }],
    }
}

/// Adds one changed field to the card that collects this field over the whole run.
fn field_problem(
    cards: &mut BTreeMap<String, Problem>,
    difference: &Difference,
    received: &[(u64, Msg)],
) {
    let Some((id, _)) = received.iter().find(|(_, msg)| *msg == difference.msg) else {
        return;
    };
    let (side, input) = match difference.leg {
        Leg::Venue => ("venue", "Expected at venue"),
        Leg::Client => ("client", "Expected at client"),
    };
    let key = &difference.key;
    let rule = format!("oms.field.{side}.{key}");
    let card = cards.entry(rule.clone()).or_insert_with(|| Problem {
        severity: Severity::Note,
        fix_first: false,
        area: Area::Order,
        direction: Direction::Received,
        rule,
        tag: key.parse().ok(),
        kind: String::new(),
        message: "OMS regression".into(),
        public: false,
        title: format!("OMS changed {} on the {side} leg", difference.field),
        what: "The OMS dropped or changed a field that it can map for a good reason.".into(),
        why: "FIX allows this, but a wrong mapping sends the order to the wrong account, desk or route.".into(),
        fix: format!(
            "Enter the right value under {input} in the test profile, for example {key}=VALUE, {key}=(dropped) or {key}=(any). A later run then passes or fails on it."
        ),
        expected: "The value that FIXTester sent, or the value in the test profile.".into(),
        hits: Vec::new(),
    });
    card.hits.push(Hit {
        id: *id,
        observed: difference.to_string(),
    });
}

/// Runs one round to its end. Returns why the suite could not finish it, if it could not.
#[allow(clippy::too_many_arguments)]
fn drive(
    lab: &Lab,
    legs: &Legs,
    versions: [Version; 2],
    rx: &Receiver<Captured>,
    mix: &mut Mix<'_>,
    traces: &mut [Trace],
    capture: &mut CaptureLog,
    ids: &mut OrderIds,
) -> Option<String> {
    let (client, client_handle) = &legs.client;
    let (venue, venue_handle) = &legs.venue;
    let start = Instant::now();
    loop {
        let now = elapsed(start);
        if let Some(reason) = interrupted(lab, client_handle, venue_handle) {
            return Some(reason);
        }
        let mut bursts: [Vec<Application>; 2] = Default::default();
        for out in mix.poll(now) {
            match Application::scripted(versions[out.leg.index()], out.kind, out.fields) {
                Ok(message) => bursts[out.leg.index()].push(message),
                Err(error) => return Some(format!("FIXTester could not send: {error}")),
            }
        }
        for (burst, handle) in bursts.into_iter().zip([client_handle, venue_handle]) {
            if let Err(error) = handle.send_burst(burst) {
                return Some(format!("FIXTester could not send: {error}"));
            }
        }
        if mix.done(now) {
            return None;
        }
        let (at, id, connection, kind) = match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Some("Inconclusive. The capture queue overflowed.".into());
            }
        };
        if matches!(kind, EventKind::Tick) {
            continue;
        }
        let event_id = capture.record(at, id, connection, kind.clone());
        let EventKind::Message(message) = kind else {
            continue;
        };
        let (leg, dialect) = if id == client.id {
            (Leg::Client, client.profile.dialect())
        } else {
            (Leg::Venue, venue.profile.dialect())
        };
        let sent = message.flow != Flow::Received;
        let msg = Msg::parse(dialect, &message.bytes);
        if msg
            .as_ref()
            .is_some_and(|m| super::ADMIN.contains(&m.kind.as_str()) || ids.is_late(leg, m, sent))
        {
            continue;
        }
        let concerned = match &msg {
            // Nobody can read the message, so it belongs to the whole round.
            None => (0..traces.len()).collect(),
            Some(msg) if sent => vec![mix.sender(leg, msg)],
            Some(msg) => mix.received(leg, msg.clone(), elapsed(start)),
        };
        for index in concerned {
            let trace = &mut traces[index];
            trace.events.push(event_id);
            trace
                .transcript
                .push(line(leg, &message.bytes, sent, start, at));
            if let Some(msg) = msg.as_ref().filter(|_| !sent) {
                trace.received.push((event_id, msg.clone()));
            }
        }
    }
}

fn interrupted(lab: &Lab, client: &Handle, venue: &Handle) -> Option<String> {
    if lab.stopped() {
        Some("Stopped by the operator.".into())
    } else if !client.active() {
        Some("The client session is not active.".into())
    } else if !venue.active() {
        Some("The venue session is not active.".into())
    } else {
        None
    }
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn line(leg: Leg, bytes: &[u8], sent: bool, start: Instant, at: Instant) -> Line {
    Line {
        leg,
        sent,
        ms: u64::try_from(at.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX),
        raw: String::from_utf8_lossy(bytes).replace('\u{1}', "|"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(kind: &str, fields: &[(u32, &str)]) -> Msg {
        Msg {
            kind: kind.into(),
            fields: fields.iter().map(|(t, v)| (*t, (*v).to_owned())).collect(),
        }
    }

    #[test]
    fn messages_about_earlier_orders_are_late_but_a_reused_id_is_not() {
        let mut ids = OrderIds::default();
        assert!(!ids.is_late(Leg::Venue, &msg("D", &[(11, "V1")]), false));
        // Still the same scenario.
        assert!(!ids.is_late(Leg::Venue, &msg("H", &[(11, "V1")]), false));
        ids.finish();
        assert!(ids.is_late(Leg::Venue, &msg("H", &[(11, "V1")]), false));
        // A late cancel makes its own new ID late as well.
        assert!(ids.is_late(Leg::Venue, &msg("F", &[(11, "V2"), (41, "V1")]), false));
        assert!(ids.is_late(Leg::Venue, &msg("H", &[(11, "V2")]), false));
        assert_eq!(ids.late, 3);
        for (leg, late) in [
            (Leg::Venue, msg("D", &[(11, "V1")])),
            (Leg::Client, msg("8", &[(11, "V1")])),
            (Leg::Venue, msg("F", &[(11, "V1"), (41, "V9")])),
        ] {
            assert!(!ids.is_late(leg, &late, false), "{late:?}");
        }
    }

    #[test]
    fn the_settings_of_a_run_without_a_profile_reach_its_orders() {
        let saved = |id, role| SavedProfile {
            id,
            profile: crate::model::Profile {
                name: String::new(),
                version: Version::Fix44,
                role,
                sender: "A".into(),
                target: "B".into(),
                address: "127.0.0.1:9876".parse().unwrap(),
                heartbeat: 30,
                dictionary: None,
            },
        };
        let config: Config = serde_json::from_str(
            r#"{"client":1,"venue":2,"symbol":"ACME","side":"2","qty":300,"price":"9.5",
                "extra":"1=ACC","reply_ms":700,"only":"full_fill"}"#,
        )
        .unwrap();
        let client = saved(1, Role::Initiator);
        let plan = config.plan(&client, &saved(2, Role::Acceptor), |_| Ok(None));
        let plan = plan.unwrap();
        let [(scenario, Ok(options))] = plan.cases.as_slice() else {
            panic!("{:?}", plan.cases);
        };
        assert_eq!(*scenario, Scenario::FullFill);
        assert_eq!(
            (options.symbol.as_str(), options.side.as_str()),
            ("ACME", "2")
        );
        assert_eq!((options.qty, options.price.as_str()), (300, "9.5"));
        assert_eq!(options.reply_ms, 700);
        assert_eq!(options.extra, [profile::TagValue::new(1, "ACC")]);
    }
}
