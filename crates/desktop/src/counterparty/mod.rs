//! Offline evidence and peer verdicts are independent of the session engine.
mod active;
mod agreements;
mod baseline;
mod dma;
pub mod fuzz;
pub mod headless;
pub(crate) mod live;
pub mod oms;
mod runner;
pub mod session_faults;
pub mod suite_report;
pub use active::Preview;
pub(crate) use live::Connection;
use live::Tap;
pub use runner::{Command, Lab, Status};
mod input;
pub use input::{MAX_BYTES, import};
mod problem;
pub use problem::{Area, Direction, Hit, Problem, Severity, Summary, plural};

use crate::{
    Result,
    dialect::{Dialect, recorded_dialect, recorded_rules},
    invalid,
    store::escape,
};
use fixreagent::{
    Difference, EventKind, Evidence, Outcome, Profile, RecordedMessage, Recording, Scenario,
    Specification,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const REVISION: &str = "c98a1650d290cceee67bf7b526ae8093ad8e0073";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum Source {
    History,
    DmaHistory,
    OmsSuite,
    SessionFaults,
    Fuzz,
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
    pub version: String,
    pub digest: String,
    pub custom_tags: String,
    #[serde(skip)]
    profile: Profile,
    #[serde(skip)]
    secondary: Option<(Profile, Recording)>,
    #[serde(skip)]
    extra_problems: Vec<Problem>,
    #[serde(skip)]
    dma: Option<dma::Scope>,
    /// Each sent message is a deliberate fault or setup for one.
    #[serde(skip)]
    faults: bool,
    /// The messages of suite scenarios in which FIXTester is wrong on purpose.
    #[serde(skip)]
    deliberate: BTreeSet<u64>,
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

    fn message(&self, id: u64) -> Result<(&Profile, &RecordedMessage)> {
        if let Some(m) = find_message(&self.recording, id)? {
            return Ok((&self.profile, m));
        }
        if let Some((profile, rec)) = &self.secondary
            && let Some(m) = find_message(rec, id)?
        {
            return Ok((profile, m));
        }
        Err(invalid("Unknown event"))
    }

    pub(super) fn export_recording(&self) -> Result<Vec<u8>> {
        let mut data = vec![];
        if let Some((_, secondary)) = &self.secondary
            && self.recording.header.version == secondary.header.version
        {
            let mut merged = self.recording.clone();
            merged.events.extend(secondary.events.iter().cloned());
            merged.events.sort_by_key(|e| (e.elapsed_ms, e.id.0));
            merged.header.end_ms = merged.header.end_ms.max(secondary.header.end_ms);
            merged.write(&mut data)?;
            return Ok(data);
        }
        self.recording.write(&mut data)?;
        Ok(data)
    }

    /// Drops the findings that the faults of FIXTester cause: about its own wrong messages, about
    /// the totals that follow an overfill, and doubts about a correct refusal. The scenario of
    /// the suite judges those reports and refusals.
    pub(super) fn without_deliberate(mut self, ids: BTreeSet<u64>) -> Self {
        use fixreagent::Scenario::{OrderProgress, OrderQuantities};
        let totals = |scenario| matches!(scenario, OrderProgress | OrderQuantities);
        for case in &mut self.cases {
            let all = case.evidence.len();
            case.evidence.retain(|evidence| {
                let ours = evidence.events.iter().any(|id| ids.contains(&id.0));
                let doubt = !matches!(evidence.outcome, Outcome::Pass | Outcome::Fail);
                !ours || !doubt && !totals(case.spec.scenario)
            });
            if case.evidence.len() < all {
                let left = case.evidence.iter().map(|evidence| evidence.outcome);
                let worst = left.min_by_key(|outcome| priority(*outcome));
                case.outcome = worst.unwrap_or(Outcome::Skipped);
            }
        }
        let totals: Vec<_> = fixreagent::catalogue()
            .filter(|spec| totals(spec.scenario))
            .map(|spec| spec.reference)
            .collect();
        self.problems.retain_mut(|problem| {
            let rule = problem.rule.as_str();
            let ours = if rule == "session.reject" || problem.area == Area::Scenario {
                let doubt = problem.severity != Severity::MustFix && !rule.starts_with("oms.");
                doubt || totals.contains(&rule)
            } else {
                problem.direction == Direction::Sent
            };
            if !ours || problem.hits.is_empty() {
                return true;
            }
            problem.hits.retain(|hit| !ids.contains(&hit.id));
            !problem.hits.is_empty()
        });
        self.summary = problem::summary(&self.problems, &self.rows);
        self.deliberate = ids;
        self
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
        let (p, m) = self.message(id)?;
        let a = p.validate(m.input());
        let diff = if let Some(other) = base.filter(|&v| v != id) {
            let (bp, bm) = self.message(other)?;
            let b = bp.validate(bm.input());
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

fn find_message(recording: &Recording, id: u64) -> Result<Option<&RecordedMessage>> {
    let Some(event) = recording.events.iter().find(|e| e.id.0 == id) else {
        return Ok(None);
    };
    if let EventKind::WriteResult { attempt, .. } = event.kind {
        return recording
            .events
            .iter()
            .find(|e| e.id == attempt)
            .and_then(|e| msg(&e.kind))
            .map(Some)
            .ok_or_else(|| invalid("Missing attempt"));
    }
    msg(&event.kind)
        .map(Some)
        .ok_or_else(|| invalid("This event has no FIX frame."))
}

pub fn analyze(recording: Recording, source: Source) -> Result<Results> {
    let p = recorded_rules(&recording.header);
    analyze_with(recording, source, p, String::new())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_pair(
    client_rec: Recording,
    venue_rec: Recording,
    source: Source,
    extra_problems: Vec<Problem>,
    dma: Option<dma::Scope>,
) -> Result<Results> {
    let cp = recorded_rules(&client_rec.header);
    let vp = recorded_rules(&venue_rec.header);
    analyze_pair_with(
        client_rec,
        venue_rec,
        source,
        cp,
        vp,
        String::new(),
        extra_problems,
        dma,
    )
}

fn analyze_leg(
    recording: &mut Recording,
    p: &Profile,
    custom_tags: &str,
) -> Result<(Vec<Problem>, Vec<Case>, Vec<Row>)> {
    let dialect = recorded_dialect(&recording.header);
    let orders = dialect.is_none_or(Dialect::standard_orders);
    let original = if custom_tags.is_empty() {
        None
    } else {
        Some(std::mem::replace(
            &mut recording.header.profile,
            p.digest().into(),
        ))
    };
    let mut checks = recording.replay(p).map_err(invalid)?.checks;
    checks.retain(|c| orders || c.finding.rule != "order.price");
    for c in &mut checks {
        if c.finding.rule == "session.test_request" {
            c.finding.tag = Some(112);
        }
    }
    let mut cases = cases_for(recording, p)?;
    // These scenarios read the standard order fields.
    cases.retain(|c| {
        orders
            || !matches!(
                c.spec.scenario,
                Scenario::OrderQuantities | Scenario::OrderProgress
            )
    });
    let rows = timeline(recording, p);
    let problems = problem::problems(&checks, &cases, &rows, p, dialect.is_some());
    if let Some(original) = original {
        recording.header.profile = original;
    }
    Ok((problems, cases, rows))
}

fn collect_limits(recordings: &[&Recording]) -> Vec<&'static str> {
    let mut limits = vec![];
    if recordings
        .iter()
        .any(|r| r.events.iter().any(|e| e.session.starts_with("history/")))
    {
        limits.push("Up to 20,000 rows or 6 MiB. Saved rows lack connection IDs and completed-write times. Each row is checked separately. No peer timeout can be established.");
    }
    if recordings.iter().any(|r| {
        r.events
            .iter()
            .any(|e| msg(&e.kind).is_some_and(|m| m.flow == fixreagent::Flow::Unknown))
    }) {
        limits.push("Unknown direction. Message diagnostics only for these frames. Text cannot establish wire checksum or length.");
    }
    if recordings
        .iter()
        .any(|r| r.events.iter().any(|e| matches!(e.kind, EventKind::Gap)))
    {
        limits.push("Capture gap. Silence across this interval cannot prove a timeout.");
    }
    limits
}

fn analyze_with(
    mut recording: Recording,
    source: Source,
    p: Profile,
    custom_tags: String,
) -> Result<Results> {
    let (problems, cases, rows) = analyze_leg(&mut recording, &p, &custom_tags)?;
    let summary = problem::summary(&problems, &rows);
    let limits = collect_limits(&[&recording]);
    let header = &recording.header;
    Ok(Results {
        source,
        revision: REVISION,
        version: p.version().begin_string().into(),
        digest: p.digest().into(),
        custom_tags,
        profile: p,
        secondary: None,
        extra_problems: vec![],
        dma: None,
        faults: false,
        deliberate: BTreeSet::new(),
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

#[allow(clippy::too_many_arguments)]
fn analyze_pair_with(
    mut client_rec: Recording,
    mut venue_rec: Recording,
    source: Source,
    cp: Profile,
    vp: Profile,
    custom_tags: String,
    extra_problems: Vec<Problem>,
    dma: Option<dma::Scope>,
) -> Result<Results> {
    let (c_probs, c_cases, c_rows) = analyze_leg(&mut client_rec, &cp, &custom_tags)?;
    let (v_probs, v_cases, v_rows) = analyze_leg(&mut venue_rec, &vp, &custom_tags)?;
    let mut rows = c_rows;
    rows.extend(v_rows);
    rows.sort_by_key(|r| (r.utc_ms.unwrap_or(i64::MAX), r.ms, r.id));

    let mut problems = c_probs;
    problems.extend(v_probs);
    problems.extend(extra_problems.iter().cloned());
    if let Some(scope) = dma {
        problems.extend(dma::correlate(&client_rec, &venue_rec, scope));
    }
    problems.sort_by_key(|p| {
        (
            p.severity,
            !p.fix_first,
            std::cmp::Reverse(p.hits.len()),
            p.hits.first().map(|h| h.id),
        )
    });

    let cases = merge_cases(c_cases, v_cases);
    let summary = problem::summary(&problems, &rows);
    let mut limits = collect_limits(&[&client_rec, &venue_rec]);
    if cp.version() != vp.version() {
        limits.push("The legs use different FIX versions. A recording holds one version, so Save recording keeps only the client leg.");
    }
    let version = if cp.version() == vp.version() {
        cp.version().begin_string().into()
    } else {
        format!(
            "{} -> {}",
            cp.version().begin_string(),
            vp.version().begin_string()
        )
    };
    let end_ms = client_rec.header.end_ms.max(venue_rec.header.end_ms);
    let reply_ms = client_rec
        .header
        .policy
        .reply_ms
        .max(venue_rec.header.policy.reply_ms);
    Ok(Results {
        source,
        revision: REVISION,
        version,
        digest: cp.digest().into(),
        custom_tags,
        profile: cp,
        secondary: Some((vp, venue_rec)),
        extra_problems,
        dma,
        faults: false,
        deliberate: BTreeSet::new(),
        reply_ms,
        end_ms,
        limits,
        cases,
        summary,
        problems,
        rows,
        recording: client_rec,
    })
}

/// Analyzes a session fault recording. The faults that FIXTester sent are not problems, and the
/// verdicts of the suite replace the FIXReagent scenarios, which know only one reaction for each.
/// The unsure session checks go too: they cannot tell a deliberate fault from a lost message.
fn analyze_faults(
    recording: Recording,
    source: Source,
    p: Profile,
    custom_tags: String,
    extra_problems: Vec<Problem>,
) -> Result<Results> {
    let mut results = analyze_with(recording, source, p, custom_tags)?;
    results.problems.retain(|p| {
        p.direction != Direction::Sent
            && p.area != Area::Scenario
            && (p.area != Area::Session || p.severity == Severity::MustFix)
    });
    results
        .problems
        .splice(0..0, extra_problems.iter().cloned());
    results.problems.sort_by_key(|p| p.severity);
    results.summary = problem::summary(&results.problems, &results.rows);
    results.extra_problems = extra_problems;
    results.faults = true;
    Ok(results)
}

fn merge_cases(primary: Vec<Case>, secondary: Vec<Case>) -> Vec<Case> {
    let mut map: std::collections::BTreeMap<fixreagent::Scenario, Case> =
        primary.into_iter().map(|c| (c.spec.scenario, c)).collect();
    for other in secondary {
        if let Some(existing) = map.get_mut(&other.spec.scenario) {
            if priority(other.outcome) < priority(existing.outcome) {
                existing.outcome = other.outcome;
            }
            existing.suggested |= other.suggested;
            existing.evidence.extend(other.evidence);
        } else {
            map.insert(other.spec.scenario, other);
        }
    }
    let mut out: Vec<Case> = map.into_values().collect();
    out.sort_by_key(|c| priority(c.outcome));
    out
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
