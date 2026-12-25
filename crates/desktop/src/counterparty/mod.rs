//! Offline evidence and peer verdicts are independent of the session engine.
mod active;
pub(crate) mod live;
pub mod oms;
mod runner;
pub use active::Preview;
pub(crate) use live::Connection;
use live::Tap;
pub use runner::{Command, Lab, Status};
mod input;
pub use input::{MAX_BYTES, import};
mod problem;
pub use problem::{Area, Direction, Hit, Problem, Severity, Summary, plural};

use crate::{Result, invalid, store::escape};
use fixreagent::{
    Difference, EventKind, Evidence, Outcome, Profile, RecordedMessage, Recording, Specification,
};
use serde::{Deserialize, Serialize};

pub const REVISION: &str = "c98a1650d290cceee67bf7b526ae8093ad8e0073";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum Source {
    History,
    Import,
    Live,
    Active,
    Replay,
}

#[derive(Debug, Serialize)]
pub struct Case {
    pub spec: Specification,
    pub outcome: Outcome,
    pub evidence: Vec<Evidence>,
    pub suggested: bool,
}

#[derive(Debug, Serialize)]
pub struct Row {
    pub id: u64,
    pub session: String,
    pub connection: u64,
    pub ms: u64,
    pub utc_ms: Option<i64>,
    /// UTC time of day, or the offset from the start when the capture has no clock.
    pub time: String,
    pub direction: Direction,
    pub flow: String,
    pub kind: String,
    pub seq: String,
    pub tags: Vec<u32>,
    pub request: String,
}

#[derive(Debug, Serialize)]
pub struct Results {
    pub source: Source,
    pub revision: &'static str,
    pub version: &'static str,
    pub digest: String,
    pub custom_tags: String,
    #[serde(skip)]
    profile: Profile,
    pub reply_ms: u64,
    pub end_ms: u64,
    pub limits: Vec<&'static str>,
    pub cases: Vec<Case>,
    pub summary: Summary,
    pub problems: Vec<Problem>,
    pub rows: Vec<Row>,
    #[serde(skip)]
    pub recording: Recording,
}

#[derive(Debug, Serialize)]
pub struct Detail {
    pub fields: Vec<Field>,
    pub raw: String,
    pub diff: Vec<Difference>,
}
#[derive(Debug, Serialize)]
pub struct Field {
    pub tag: u32,
    pub name: String,
    pub value: String,
    pub offset: usize,
    pub path: Vec<fixreagent::Entry>,
}

fn visible(tag: u32) -> bool {
    matches!(
        tag,
        8 | 9
            | 10
            | 34
            | 35
            | 36
            | 43
            | 45
            | 49
            | 52
            | 56
            | 97
            | 98
            | 108
            | 112
            | 122
            | 123
            | 141
            | 371
            | 372
            | 373
            | 7
            | 16
            | 54
            | 39
            | 150
    )
}

/// How much of each value the inspector shows.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum View {
    /// Every value except credentials.
    #[default]
    Full,
    /// Only session and routing values.
    Private,
    /// The original bytes, credentials included.
    Original,
}

fn credential(tag: u32) -> bool {
    matches!(tag, 89 | 91 | 96 | 553 | 554 | 925)
}

fn msg(kind: &EventKind) -> Option<&RecordedMessage> {
    match kind {
        EventKind::Message(m) | EventKind::Attempt(m) => Some(m),
        _ => None,
    }
}

impl Results {
    // Keep only aggregate verdicts when the user replaces the baseline recording.
    fn scores(&self) -> fixreagent::Coverage {
        fixreagent::Coverage {
            version: self.recording.header.version,
            profile: self.digest.clone(),
            reply_ms: self.reply_ms,
            cases: self
                .cases
                .iter()
                .map(|c| {
                    (
                        c.spec.scenario,
                        fixreagent::CaseResult {
                            outcome: c.outcome,
                            evidence: vec![],
                        },
                    )
                })
                .collect(),
        }
    }

    fn message(&self, id: u64) -> Result<&RecordedMessage> {
        let event = self
            .recording
            .events
            .iter()
            .find(|e| e.id.0 == id)
            .ok_or_else(|| invalid("Unknown event"))?;
        if let EventKind::WriteResult { attempt, .. } = event.kind {
            return self
                .recording
                .events
                .iter()
                .find(|e| e.id == attempt)
                .and_then(|e| msg(&e.kind))
                .ok_or_else(|| invalid("Missing attempt"));
        }
        msg(&event.kind).ok_or_else(|| invalid("This event has no FIX frame."))
    }

    pub fn row(&self, id: u64) -> Option<&Row> {
        self.rows
            .binary_search_by_key(&id, |r| r.id)
            .ok()
            .map(|i| &self.rows[i])
            .or_else(|| self.rows.iter().find(|r| r.id == id))
    }

    /// Problems that list this message, with their index in `problems`.
    pub fn problems_for(&self, id: u64) -> impl Iterator<Item = (usize, &Problem)> {
        self.problems
            .iter()
            .enumerate()
            .filter(move |(_, p)| p.hits.binary_search_by_key(&id, |h| h.id).is_ok())
    }

    pub fn inspect(&self, id: u64, base: Option<u64>, view: View) -> Result<Detail> {
        let p = &self.profile;
        let m = self.message(id)?;
        let a = p.validate(m.input());
        let diff = if let Some(other) = base.filter(|&v| v != id) {
            let b = p.validate(self.message(other)?.input());
            fixreagent::compare(&b, &a, &fixreagent::CompareOptions::default())
        } else {
            vec![]
        };
        let fields: Vec<_> = a
            .fields
            .iter()
            .map(|f| Field {
                tag: f.tag,
                name: p.field(f.tag).map_or_default(|d| d.name.clone()),
                value: if f.masked
                    || match view {
                        View::Full => credential(f.tag),
                        View::Private => !visible(f.tag),
                        View::Original => false,
                    } {
                    "••••".into()
                } else {
                    escape(f.value)
                },
                offset: f.span.start,
                path: f.path.clone(),
            })
            .collect();
        let raw = if view == View::Original {
            escape(&m.bytes)
        } else {
            use std::fmt::Write;
            let mut text = String::new();
            for f in &fields {
                let _ = write!(text, "{}={}|", f.tag, f.value);
            }
            text
        };
        Ok(Detail { fields, raw, diff })
    }
}

pub fn analyze(recording: Recording, source: Source) -> Result<Results> {
    let p = Profile::standard(recording.header.version);
    analyze_with(recording, source, p, String::new())
}

fn analyze_with(
    mut recording: Recording,
    source: Source,
    p: Profile,
    custom_tags: String,
) -> Result<Results> {
    // Only a previously verified recording can be re-scored. Keep its original
    // dictionary identity for export, including after a custom replay.
    let original = if custom_tags.is_empty() {
        None
    } else {
        Some(std::mem::replace(
            &mut recording.header.profile,
            p.digest().into(),
        ))
    };
    let mut checks = recording.replay(&p).map_err(invalid)?.checks;
    for c in &mut checks {
        if c.finding.rule == "session.test_request" {
            c.finding.tag = Some(112);
        }
    }
    let cases = cases_for(&recording, &p)?;
    let rows = timeline(&recording, &p);
    let problems = problem::problems(&checks, &cases, &rows, &p);
    let summary = problem::summary(&problems, &rows);
    if let Some(original) = original {
        recording.header.profile = original;
    }
    let header = &recording.header;
    let mut limits = vec![];
    if recording
        .events
        .iter()
        .any(|e| e.session.starts_with("history/"))
    {
        limits.push("Up to 20,000 rows or 6 MiB. Saved rows lack connection IDs and completed-write times. Each row is checked separately. No peer timeout can be established.");
    }
    if recording
        .events
        .iter()
        .any(|e| msg(&e.kind).is_some_and(|m| m.flow == fixreagent::Flow::Unknown))
    {
        limits.push("Unknown direction. Message diagnostics only for these frames. Text cannot establish wire checksum or length.");
    }
    if recording
        .events
        .iter()
        .any(|e| matches!(e.kind, EventKind::Gap))
    {
        limits.push("Capture gap. Silence across this interval cannot prove a timeout.");
    }
    Ok(Results {
        source,
        revision: REVISION,
        version: p.version().begin_string(),
        digest: p.digest().into(),
        custom_tags,
        profile: p,
        reply_ms: header.policy.reply_ms,
        end_ms: header.end_ms,
        limits,
        cases,
        summary,
        problems,
        rows,
        recording,
    })
}

fn priority(o: Outcome) -> u8 {
    match o {
        Outcome::Fail => 0,
        Outcome::TestError => 1,
        Outcome::Inconclusive => 2,
        Outcome::Unsupported | Outcome::Observation => 3,
        Outcome::Pass => 4,
        Outcome::Skipped => 5,
    }
}

pub fn verdict(o: Outcome) -> String {
    if o == Outcome::Skipped {
        "Untested".into()
    } else {
        format!("{o:?}")
    }
}

fn cases_for(recording: &Recording, p: &Profile) -> Result<Vec<Case>> {
    let mut coverage = recording.coverage(p).map_err(invalid)?;
    let suggested = coverage.missing(false);
    let mut cases = Vec::new();
    for spec in fixreagent::catalogue() {
        let mut result = coverage
            .cases
            .remove(&spec.scenario)
            .ok_or_else(|| invalid("Missing case"))?;
        if spec.scenario == fixreagent::Scenario::OrderQuantities {
            for evidence in &mut result.evidence {
                if evidence.reason.starts_with("38=") {
                    evidence.reason =
                        "Check tags 38, 14, 151 and 39. Reveal fields for quantities.".into();
                }
            }
        }
        if spec.scenario == fixreagent::Scenario::PeerLogon
            && result.outcome != Outcome::Skipped
            && recording
                .events
                .iter()
                .any(|e| e.session.starts_with("history/"))
        {
            result.outcome = Outcome::Inconclusive;
            for evidence in &mut result.evidence {
                evidence.outcome = Outcome::Inconclusive;
                evidence.reason = "Missing connection start. The Logon may be a reply.".into();
            }
        }
        cases.push(Case {
            suggested: suggested.contains(&spec.scenario),
            spec,
            outcome: result.outcome,
            evidence: result.evidence,
        });
    }
    cases.sort_by_key(|c| priority(c.outcome));
    Ok(cases)
}
fn timeline(recording: &Recording, p: &Profile) -> Vec<Row> {
    let mut rows = vec![];

    for e in &recording.events {
        let mut row = Row {
            id: e.id.0,
            session: e.session.clone(),
            connection: e.connection.0,
            ms: e.elapsed_ms,
            utc_ms: None,
            time: format!("+{} ms", e.elapsed_ms),
            direction: Direction::Unknown,
            flow: String::new(),
            kind: String::new(),
            seq: String::new(),
            tags: vec![],
            request: String::new(),
        };
        if let Some(m) = msg(&e.kind) {
            let a = p.validate(m.input());
            row.flow = format!("{:?}", m.flow);
            row.direction = m.flow.into();
            row.utc_ms = m.utc_ms;
            if let Some(ms) = m.utc_ms {
                let ms = ms.rem_euclid(86_400_000);
                row.time = format!(
                    "{:02}:{:02}:{:02}.{:03}",
                    ms / 3_600_000,
                    ms / 60_000 % 60,
                    ms / 1000 % 60,
                    ms % 1000
                );
            }
            row.kind = a.text(35).unwrap_or("?").into();
            row.seq = a.text(34).unwrap_or_default().into();
            row.request = a.text(112).unwrap_or_default().into();
            row.tags = a.fields.iter().map(|f| f.tag).collect();
        } else {
            row.flow = match e.kind {
                EventKind::WriteResult { attempt, flow } => format!("{flow:?} for #{}", attempt.0),
                _ => format!("{:?}", e.kind),
            };
        }
        rows.push(row);
    }
    rows
}
