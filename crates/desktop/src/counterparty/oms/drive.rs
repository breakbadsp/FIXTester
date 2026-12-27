//! Runs the suite on two live Workstation sessions.
use super::{Leg, Msg, Options, Run, Scenario};
use crate::counterparty::live::Captured;
use crate::counterparty::{Area, Direction, Hit, Lab, Problem, Severity, input};
use crate::model::Application;
use crate::store::SavedProfile;
use crate::transport::Handle;
use crate::{Result, invalid};
use fix_dict::Version;
use fix_session::Role;
use fixreagent::{ConnectionId, Event, EventId, EventKind, Flow, Recording};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The operator's suite settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub client: i64,
    pub venue: i64,
    pub symbol: String,
    pub side: String,
    pub qty: u64,
    pub price: String,
    /// `Tag=Value` pairs separated by `;` or new lines, added to each client request.
    #[serde(default)]
    pub extra: String,
    pub reply_ms: u64,
    /// One scenario, or all of them.
    #[serde(default)]
    pub only: Option<Scenario>,
}

impl Config {
    pub(crate) fn options(&self, client: &SavedProfile, venue: &SavedProfile) -> Result<Options> {
        if client.profile.role != Role::Initiator {
            return Err(invalid("Choose an initiator session for the client leg."));
        }
        if venue.profile.role != Role::Acceptor {
            return Err(invalid("Choose an acceptor session for the venue leg."));
        }
        let mut extra = Vec::new();
        for pair in self
            .extra
            .split([';', '\n'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let (tag, value) = pair
                .split_once('=')
                .ok_or_else(|| invalid("Write each additional tag as Tag=Value."))?;
            let tag = tag
                .trim()
                .parse::<u32>()
                .map_err(|_| invalid("Enter a numeric additional tag."))?;
            extra.push((tag, value.trim().to_owned()));
        }
        let utc_ms = crate::model::now().0;
        let options = Options {
            symbol: self.symbol.trim().to_owned(),
            side: self.side.clone(),
            qty: self.qty,
            price: self.price.trim().to_owned(),
            extra,
            reply_ms: self.reply_ms,
            client: client.profile.version,
            venue: venue.profile.version,
            prefix: format!("FT{utc_ms:x}"),
            utc_ms,
        };
        options.check()?;
        Ok(options)
    }

    pub(crate) fn scenarios(&self) -> Vec<Scenario> {
        self.only
            .map_or_else(|| Scenario::ALL.to_vec(), |s| vec![s])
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
    pub transcript: Vec<Line>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteReport {
    pub client: String,
    pub venue: String,
    pub client_version: &'static str,
    pub venue_version: &'static str,
    /// Why the run ended before its last scenario finished, if it did.
    pub halted: Option<String>,
    pub results: Vec<ScenarioResult>,
}

impl SuiteReport {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn summary(&self) -> String {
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
pub(crate) fn run_suite(
    lab: &Lab,
    legs: &Legs,
    options: &Options,
    scenarios: &[Scenario],
) -> SuiteOutput {
    let client = &legs.client.0;
    let venue = &legs.venue.0;
    let mut report = SuiteReport {
        client: client.profile.name.clone(),
        venue: venue.profile.name.clone(),
        client_version: options.client.begin_string(),
        venue_version: options.venue.begin_string(),
        halted: None,
        results: Vec::with_capacity(scenarios.len()),
    };
    let mut capture = CaptureLog::new(client, venue, options.reply_ms);
    let mut problems = Vec::new();
    let rx = lab.tap.attach([client.id, venue.id]);
    let mut halted: Option<String> = None;
    let mut ids = OrderIds::default();
    for (index, &scenario) in scenarios.iter().enumerate() {
        let mut result = ScenarioResult {
            scenario,
            title: scenario.title(),
            outcome: Outcome::Skipped,
            reason: String::new(),
            notes: Vec::new(),
            transcript: Vec::new(),
        };
        let mut event_ids = Vec::new();
        if let Some(reason) = &halted {
            reason.clone_into(&mut result.reason);
        } else if scenario.requires_fix43()
            && (options.client == Version::Fix42 || options.venue == Version::Fix42)
        {
            result.reason = "Requires FIX.4.3 or FIX.4.4 on both legs.".into();
        } else {
            lab.progress(&format!(
                "OMS regression · {}/{} · {}",
                index + 1,
                scenarios.len(),
                scenario.title()
            ));
            let mut run = Run::new(options, scenario, index);
            let stopped = drive(
                lab,
                legs,
                options,
                &rx,
                &mut run,
                &mut result.transcript,
                &mut capture,
                &mut event_ids,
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
        }
        report.results.push(result);
    }
    lab.tap.detach();
    SuiteOutput {
        report,
        client_rec: capture.client_rec,
        venue_rec: capture.venue_rec,
        problems,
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
                Application::new(version, out.kind, out.fields).and_then(|m| handle.send(m))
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
}
