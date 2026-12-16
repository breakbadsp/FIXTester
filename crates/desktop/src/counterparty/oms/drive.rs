//! Runs the suite on two live Workstation sessions.
use super::{Leg, Msg, Options, Run, Scenario};
use crate::counterparty::Lab;
use crate::counterparty::live::Captured;
use crate::model::Application;
use crate::store::SavedProfile;
use crate::transport::Handle;
use crate::{Result, invalid};
use fix_session::Role;
use fixreagent::{EventKind, Flow};
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The operator's suite settings.
#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

pub(crate) fn run_suite(
    lab: &Lab,
    legs: &Legs,
    options: &Options,
    scenarios: &[Scenario],
) -> SuiteReport {
    let client = &legs.client.0;
    let venue = &legs.venue.0;
    let mut report = SuiteReport {
        client: client.profile.name.clone(),
        venue: venue.profile.name.clone(),
        client_version: options.client.begin_string(),
        venue_version: options.venue.begin_string(),
        results: Vec::with_capacity(scenarios.len()),
    };
    let rx = lab.tap.attach([client.id, venue.id]);
    let mut halted: Option<String> = None;
    for (index, &scenario) in scenarios.iter().enumerate() {
        let mut result = ScenarioResult {
            scenario,
            title: scenario.title(),
            outcome: Outcome::Skipped,
            reason: String::new(),
            notes: Vec::new(),
            transcript: Vec::new(),
        };
        if let Some(reason) = &halted {
            reason.clone_into(&mut result.reason);
        } else {
            lab.progress(&format!(
                "OMS regression · {}/{} · {}",
                index + 1,
                scenarios.len(),
                scenario.title()
            ));
            let mut run = Run::new(options, scenario, index);
            let stopped = drive(lab, legs, options, &rx, &mut run, &mut result.transcript);
            let verdict = run.verdict();
            if let Some(reason) = stopped {
                result.outcome = Outcome::Inconclusive;
                result.reason.clone_from(&reason);
                halted = Some(format!("Not run. {reason}"));
            } else {
                result.outcome = if verdict.pass {
                    Outcome::Pass
                } else {
                    Outcome::Fail
                };
                result.reason = verdict.reason;
            }
            result.notes = verdict.notes;
        }
        report.results.push(result);
    }
    lab.tap.detach();
    report
}

/// Runs one scenario to its end. Returns why the suite could not finish it, if it could not.
fn drive(
    lab: &Lab,
    legs: &Legs,
    options: &Options,
    rx: &Receiver<Captured>,
    run: &mut Run<'_>,
    transcript: &mut Vec<Line>,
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
            Ok((at, id, _, EventKind::Message(message))) => {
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
                transcript.push(line(leg, &message.bytes, sent, start, at));
                if let Some(msg) = msg
                    && !sent
                {
                    run.received(leg, msg);
                }
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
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
