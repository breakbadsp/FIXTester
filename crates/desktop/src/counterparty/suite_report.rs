//! The saved form of a suite run. It holds plain strings, so a report from an older FIXTester
//! still reads after a scenario is renamed or removed, and another suite can add its results.
use super::baseline::Comparison;
use super::{credential, oms};
use crate::{Result, invalid};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::Path;

pub use super::oms::Outcome;

const FORMAT: &str = "fixtester-suite-report";
/// Raise this only when an older reader would misread the file. New optional fields do not need it.
const FORMAT_VERSION: u64 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub format: String,
    pub format_version: u64,
    pub tool: String,
    /// UTC, ISO 8601.
    pub started: String,
    pub duration_ms: u64,
    pub suites: Vec<Suite>,
    /// What changed from the baseline of this run. A later run ignores it.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suite {
    pub name: String,
    pub sessions: Vec<Session>,
    /// The run kept several orders open at the same time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixed: Option<oms::Mixed>,
    /// Why the run ended before its last scenario finished, if it did.
    pub halted: Option<String>,
    pub results: Vec<CaseResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub leg: String,
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub title: String,
    pub outcome: Outcome,
    pub reason: String,
    pub notes: Vec<String>,
    pub transcript: Vec<Line>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub leg: String,
    pub sent: bool,
    pub ms: u64,
    pub raw: String,
}

impl Report {
    pub fn new(started_ms: u64, duration_ms: u64, suites: Vec<Suite>) -> Self {
        Self {
            format: FORMAT.into(),
            format_version: FORMAT_VERSION,
            tool: crate::VERSION.into(),
            started: iso_time(started_ms),
            duration_ms,
            suites,
            comparison: None,
        }
    }

    /// Reads a saved report for use as a baseline.
    pub fn read_baseline(path: &Path) -> Result<Self> {
        let fail = |text: String| invalid(format!("Baseline {}: {text}", path.display()));
        let raw = std::fs::read(path).map_err(|e| fail(e.to_string()))?;
        Self::parse_baseline(&raw).map_err(|e| fail(e.to_string()))
    }

    fn parse_baseline(raw: &[u8]) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_slice(raw).map_err(|e| invalid(format!("Not JSON: {e}")))?;
        if value["format"] != FORMAT {
            return Err(invalid("This is not a FIXTester suite report."));
        }
        if value["format_version"] != FORMAT_VERSION {
            return Err(invalid(format!(
                "Report format {} is not supported. This FIXTester reads format {FORMAT_VERSION}.",
                value["format_version"]
            )));
        }
        let report: Self =
            serde_json::from_value(value).map_err(|e| invalid(format!("Damaged report: {e}")))?;
        if report.suites.iter().all(|s| s.results.is_empty()) {
            return Err(invalid("The report has no results."));
        }
        if let Some(reason) = report.suites.iter().find_map(|s| s.halted.as_deref()) {
            return Err(invalid(format!("The run was cut short: {reason}")));
        }
        Ok(report)
    }

    pub fn json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).map_err(|e| invalid(format!("Cannot write report: {e}")))
    }
}

impl Suite {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn ran(&self) -> bool {
        self.results.iter().any(|r| r.outcome != Outcome::Skipped)
    }

    pub(super) fn summary(&self) -> String {
        let mixed = self.mixed.map_or_default(|mixed| format!(" · {mixed}"));
        format!(
            "{}{mixed} · {} passed · {} failed · {} inconclusive · {} skipped",
            self.name,
            self.count(Outcome::Pass),
            self.count(Outcome::Fail),
            self.count(Outcome::Inconclusive),
            self.count(Outcome::Skipped),
        )
    }
}

impl From<&oms::SuiteReport> for Suite {
    fn from(report: &oms::SuiteReport) -> Self {
        let session = |leg: &str, name: &str, version: &str| Session {
            leg: leg.into(),
            name: name.into(),
            version: version.into(),
        };
        Self {
            name: if report.outage {
                "oms_outage"
            } else {
                "oms_regression"
            }
            .into(),
            sessions: vec![
                session("client", &report.client, report.client_version),
                session("venue", &report.venue, report.venue_version),
            ],
            mixed: report.mixed,
            halted: report.halted.clone(),
            results: report
                .results
                .iter()
                .map(|r| CaseResult {
                    id: match r.copy {
                        1 => wire_name(&r.scenario),
                        copy => format!("{}_{copy}", wire_name(&r.scenario)),
                    },
                    title: r.title.into(),
                    outcome: r.outcome,
                    reason: r.reason.clone(),
                    // The baseline comparison reads the notes, so a new difference shows there.
                    notes: r
                        .notes
                        .iter()
                        .cloned()
                        .chain(r.differences.iter().map(ToString::to_string))
                        .collect(),
                    transcript: r
                        .transcript
                        .iter()
                        .map(|l| Line {
                            leg: wire_name(&l.leg),
                            sent: l.sent,
                            ms: l.ms,
                            raw: mask_credentials(&l.raw),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

/// The serialized name of a unit enum value.
fn wire_name(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The fields of a `|` separated transcript line. A `|` inside a value makes a part without a tag.
pub(super) fn fields(raw: &str) -> impl Iterator<Item = (Option<u32>, &str)> {
    raw.split('|').map(|part| {
        part.split_once('=')
            .and_then(|(tag, value)| Some((Some(tag.parse().ok()?), value)))
            .unwrap_or((None, part))
    })
}

fn mask_credentials(raw: &str) -> String {
    let mut secret = false;
    let mut out = Vec::new();
    for (tag, value) in fields(raw) {
        match tag {
            Some(tag) => {
                secret = credential(tag);
                out.push(format!("{tag}={}", if secret { "••••" } else { value }));
            }
            // The rest of a credential that contains the separator.
            None if secret && !value.is_empty() => {}
            None => out.push(value.to_owned()),
        }
    }
    out.join("|")
}

fn iso_time(utc_ms: u64) -> String {
    let mut buffer = [0; 21];
    let text = fix_codec::write_utc_timestamp(fix_codec::UtcMillis(utc_ms), &mut buffer);
    let text = String::from_utf8_lossy(text);
    format!(
        "{}-{}-{}T{}Z",
        &text[..4],
        &text[4..6],
        &text[6..8],
        &text[9..]
    )
}

/// Peer text for a terminal or an XML file: no control characters.
pub(super) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

fn xml(text: &str) -> String {
    printable(text)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// JUnit XML. It has a failure or an error exactly when the run does not exit with 0, so a known
/// failure is a skipped test. `expected` tells whether a result is as expected.
pub(super) fn junit(report: &Report, expected: impl Fn(&Suite, &CaseResult) -> bool) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites>\n");
    for suite in &report.suites {
        let mut body = String::new();
        let (mut failures, mut errors, mut skipped) = (0, 0, 0);
        for r in &suite.results {
            let _ = write!(
                body,
                "    <testcase classname=\"{}\" name=\"{}\"",
                xml(&suite.name),
                xml(&r.id)
            );
            if r.outcome == Outcome::Pass {
                body.push_str("/>\n");
                continue;
            }
            let (element, count) = if expected(suite, r) {
                ("skipped", &mut skipped)
            } else if r.outcome == Outcome::Fail {
                ("failure", &mut failures)
            } else {
                ("error", &mut errors)
            };
            *count += 1;
            let _ = writeln!(
                body,
                "><{element} message=\"{:?}: {}\"/></testcase>",
                r.outcome,
                xml(&r.reason)
            );
        }
        let halted = match &suite.halted {
            Some(reason) => Some(format!("The run was cut short: {reason}")),
            None if !suite.ran() => Some("No scenario ran.".into()),
            None => None,
        };
        if let Some(reason) = &halted {
            errors += 1;
            let _ = writeln!(
                body,
                "    <testcase classname=\"{}\" name=\"complete_run\"><error message=\"{}\"/></testcase>",
                xml(&suite.name),
                xml(reason)
            );
        }
        let _ = writeln!(
            out,
            "  <testsuite name=\"{}\" timestamp=\"{}\" tests=\"{}\" failures=\"{failures}\" errors=\"{errors}\" skipped=\"{skipped}\">\n{body}  </testsuite>",
            xml(&suite.name),
            xml(&report.started),
            suite.results.len() + usize::from(halted.is_some()),
        );
    }
    out.push_str("</testsuites>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_baseline_must_be_a_complete_report_of_a_known_format() {
        let suite = |halted: Option<&str>, count: usize| Suite {
            name: "oms_regression".into(),
            sessions: vec![],
            mixed: None,
            halted: halted.map(str::to_owned),
            results: vec![
                CaseResult {
                    id: "new_ack".into(),
                    title: "New".into(),
                    outcome: Outcome::Pass,
                    reason: String::new(),
                    notes: vec![],
                    transcript: vec![],
                };
                count
            ],
        };
        let bytes = |suite| Report::new(0, 5, vec![suite]).json().unwrap();
        let error = |raw: &[u8]| Report::parse_baseline(raw).unwrap_err().to_string();

        let good = bytes(suite(None, 1));
        let report = Report::parse_baseline(&good).unwrap();
        assert_eq!(report.started, "1970-01-01T00:00:00.000Z");
        assert_eq!(report.suites[0].results[0].id, "new_ack");

        assert!(error(&bytes(suite(None, 0))).contains("no results"));
        assert!(error(&bytes(suite(Some("Session lost."), 1))).contains("cut short"));
        assert!(error(b"{").contains("Not JSON"));
        assert!(error(b"[]").contains("not a FIXTester suite report"));
        let text = String::from_utf8(good.clone()).unwrap();
        let newer = text.replace("\"format_version\": 1", "\"format_version\": 2");
        assert!(error(newer.as_bytes()).contains("format 2 is not supported"));
        // An unknown outcome must not read as some other outcome.
        assert!(error(text.replace("\"Pass\"", "\"Great\"").as_bytes()).contains("Damaged"));
        // A later FIXTester can add fields.
        let extra = text.replacen('{', "{\"future\": 1,", 1);
        assert!(Report::parse_baseline(extra.as_bytes()).is_ok());
    }

    #[test]
    fn transcripts_hold_no_credentials() {
        assert_eq!(
            mask_credentials("8=FIX.4.4|553=user|554=a|b c|58=x|y|925=n=1|10=000|"),
            "8=FIX.4.4|553=••••|554=••••|58=x|y|925=••••|10=000|"
        );
    }

    #[test]
    fn a_field_difference_is_a_note_of_the_saved_result() {
        let msg = oms::Msg {
            kind: "D".into(),
            fields: vec![],
        };
        let difference = oms::Difference {
            leg: oms::Leg::Venue,
            field: "Account (1)".into(),
            key: "1".into(),
            sent: "ACC".into(),
            received: None,
            msg,
        };
        let result = oms::ScenarioResult {
            scenario: oms::CaseId::Scenario(oms::Scenario::NewAck),
            copy: 1,
            title: "New",
            outcome: Outcome::Pass,
            reason: String::new(),
            notes: vec!["First".into()],
            differences: vec![difference],
            transcript: vec![],
        };
        let suite = Suite::from(&oms::SuiteReport {
            client: "C".into(),
            venue: "V".into(),
            client_version: "FIX.4.4",
            venue_version: "FIX.4.4",
            preflight: false,
            mixed: None,
            outage: false,
            halted: None,
            results: vec![result],
        });
        let notes = &suite.results[0].notes;
        assert_eq!((notes.len(), notes[0].as_str()), (2, "First"));
        assert!(notes[1].contains("Account (1)"), "{notes:?}");
    }
}
