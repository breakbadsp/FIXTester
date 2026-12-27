//! Runs the suite on two live Workstation sessions.
use super::profile::{self, Layer};
use super::{Difference, Leg, Msg, Options, Run, Scenario};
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
}

/// A checked run: the options of each scenario, or why it does not run.
#[derive(Debug)]
pub(crate) struct Plan {
    cases: Vec<(Scenario, std::result::Result<Options, String>)>,
    versions: [Version; 2],
    preflight: bool,
    /// The agreed tags and values of the client and the venue leg.
    pub allowed: [String; 2],
}

impl Plan {
    /// The longest time that one step of the run can wait for the OMS.
    pub fn longest_wait_ms(&self) -> u64 {
        let options = self
            .cases
            .iter()
            .filter_map(|(_, options)| options.as_ref().ok());
        options
            .map(|options| options.reply_ms.max(options.people_ms.unwrap_or_default()))
            .max()
            .unwrap_or_default()
    }
}

impl Config {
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
        if let Some(suite) = &group.suite {
            suite.validate()?;
        }
        if !self.symbol.trim().is_empty() {
            let suite = group.suite.get_or_insert_default();
            self.symbol.clone_into(&mut suite.system.normal);
        }
        Ok(group)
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
        let group = self.group(saved)?;
        let number = |value: u64| {
            if value == 0 {
                String::new()
            } else {
                value.to_string()
            }
        };
        let direct = Layer {
            side: self.side.clone(),
            qty: number(self.qty),
            price: self.price.clone(),
            reply_ms: number(self.reply_ms),
            client_tags: self.extra.clone(),
            ..Layer::default()
        };
        let utc_ms = crate::model::now().0;
        let versions = [client.profile.version, venue.profile.version];
        let session = profile::Session {
            client: versions[0],
            venue: versions[1],
            prefix: format!("FT{utc_ms:x}"),
            utc_ms,
        };
        let scenarios = match self.only {
            Some(scenario) => vec![scenario],
            None if self.preflight => vec![Scenario::NewAck],
            None => Scenario::ALL.to_vec(),
        };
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
        Ok(Plan {
            cases,
            versions,
            preflight: self.preflight,
            allowed: versions.map(|version| profile::allowed(&group, &direct, version)),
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
    pub scenario: Scenario,
    pub title: &'static str,
    pub outcome: Outcome,
    pub reason: String,
    pub notes: Vec<String>,
    /// Fields that the OMS changed where FIX allows it. Expected values can settle them.
    pub differences: Vec<Difference>,
    pub transcript: Vec<Line>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteReport {
    pub client: String,
    pub venue: String,
    pub client_version: &'static str,
    pub venue_version: &'static str,
    /// The run sent one order to check the setup.
    pub preflight: bool,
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
        format!(
            "OMS regression · {} passed · {} failed · {} inconclusive · {} skipped",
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

#[allow(clippy::too_many_lines)] // One linear pass over the scenarios.
pub(crate) fn run_suite(lab: &Lab, legs: &Legs, plan: &Plan) -> SuiteOutput {
    let client = &legs.client.0;
    let venue = &legs.venue.0;
    let mut report = SuiteReport {
        client: client.profile.name.clone(),
        venue: venue.profile.name.clone(),
        client_version: plan.versions[0].begin_string(),
        venue_version: plan.versions[1].begin_string(),
        preflight: plan.preflight,
        halted: None,
        results: Vec::with_capacity(plan.cases.len()),
    };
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
    for (index, (scenario, options)) in plan.cases.iter().enumerate() {
        let scenario = *scenario;
        let mut result = ScenarioResult {
            scenario,
            title: scenario.title(),
            outcome: Outcome::Skipped,
            reason: String::new(),
            notes: Vec::new(),
            differences: Vec::new(),
            transcript: Vec::new(),
        };
        let mut event_ids = Vec::new();
        if let Some(reason) = &halted {
            reason.clone_into(&mut result.reason);
        } else if let Err(reason) = options {
            reason.clone_into(&mut result.reason);
        } else if let Ok(options) = options {
            lab.progress(&format!(
                "OMS regression · {}/{} · {}",
                index + 1,
                plan.cases.len(),
                scenario.title()
            ));
            let mut run = if plan.preflight {
                Run::preflight(options, scenario, index)
            } else {
                Run::new(options, scenario, index)
            };
            let mut received = Vec::new();
            let stopped = drive(
                lab,
                legs,
                options,
                &rx,
                &mut run,
                &mut result.transcript,
                &mut capture,
                &mut event_ids,
                &mut received,
                &mut ids,
            );
            ids.finish();
            let verdict = run.verdict();
            if let Some(reason) = stopped {
                result.outcome = Outcome::Inconclusive;
                result.reason.clone_from(&reason);
                halted = Some(format!("Not run. {reason}"));
                report.halted = Some(reason);
            } else {
                result.outcome = if verdict.pass {
                    Outcome::Pass
                } else if verdict.declined {
                    Outcome::Inconclusive
                } else {
                    Outcome::Fail
                };
                result.reason = verdict.reason;
            }
            result.notes = verdict.notes;
            if ids.late > 0 {
                result.notes.push(format!(
                    "Ignored {} late message(s) of earlier scenarios.",
                    ids.late
                ));
                ids.late = 0;
            }
            problems.extend(result_problem(&result, &event_ids));
            if scenario.is_faulty() {
                deliberate.extend(&event_ids);
            }
            for difference in &verdict.differences {
                field_problem(&mut fields, difference, &received);
            }
            result.differences = verdict.differences;
        }
        report.results.push(result);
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

/// Runs one scenario to its end. Returns why the suite could not finish it, if it could not.
#[allow(clippy::too_many_arguments)]
fn drive(
    lab: &Lab,
    legs: &Legs,
    options: &Options,
    rx: &Receiver<Captured>,
    run: &mut Run<'_>,
    transcript: &mut Vec<Line>,
    capture: &mut CaptureLog,
    event_ids: &mut Vec<u64>,
    received: &mut Vec<(u64, Msg)>,
    ids: &mut OrderIds,
) -> Option<String> {
    let (client, client_handle) = &legs.client;
    let venue_handle = &legs.venue.1;
    let start = Instant::now();
    loop {
        let now = elapsed(start);
        if let Some(reason) = interrupted(lab, client_handle, venue_handle) {
            return Some(reason);
        }
        for out in run.poll(now) {
            let (version, handle) = match out.leg {
                Leg::Client => (options.client, client_handle),
                Leg::Venue => (options.venue, venue_handle),
            };
            if let Err(error) =
                Application::scripted(version, out.kind, out.fields).and_then(|m| handle.send(m))
            {
                return Some(format!("FIXTester could not send: {error}"));
            }
        }
        if run.done(now) {
            return None;
        }
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok((at, id, connection, kind)) => {
                if matches!(kind, EventKind::Tick) {
                    continue;
                }
                let event_id = capture.record(at, id, connection, kind.clone());
                if let EventKind::Message(message) = kind {
                    let leg = if id == client.id {
                        Leg::Client
                    } else {
                        Leg::Venue
                    };
                    let sent = message.flow != Flow::Received;
                    let msg = Msg::parse(&message.bytes);
                    if msg
                        .as_ref()
                        .is_some_and(|m| super::ADMIN.contains(&m.kind.as_str()))
                    {
                        continue;
                    }
                    if let Some(msg) = &msg
                        && ids.is_late(leg, msg, sent)
                    {
                        continue;
                    }
                    event_ids.push(event_id);
                    transcript.push(line(leg, &message.bytes, sent, start, at));
                    if let Some(msg) = msg
                        && !sent
                    {
                        received.push((event_id, msg.clone()));
                        run.received(leg, msg);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Some("Inconclusive. The capture queue overflowed.".into());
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
