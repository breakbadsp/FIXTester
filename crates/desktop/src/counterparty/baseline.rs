//! Compares a suite run with an earlier one and decides how the run ends.
use super::suite_report::{CaseResult, Outcome, Report, Suite, fields, printable};
use serde::Serialize;
use std::fmt::Write as _;

/// The exit codes of a headless suite run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    AsExpected = 0,
    Unexpected = 1,
    /// Nothing ran, or the run was cut short. This wins over a failure before the cut.
    Incomplete = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// Worse than the baseline.
    Regressed,
    /// A failed or inconclusive scenario passes now.
    Fixed,
    /// Not worse, but the outcome, the reason or a note is different.
    Changed,
    Added,
    Removed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Delta {
    pub suite: String,
    pub id: String,
    pub change: Change,
    pub before: Option<State>,
    pub after: Option<State>,
}

#[derive(Debug, Clone, Serialize)]
pub struct State {
    pub outcome: Outcome,
    pub reason: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub baseline_started: String,
    pub baseline_tool: String,
    /// Differences in the setup that can explain a change.
    pub warnings: Vec<String>,
    pub deltas: Vec<Delta>,
}

/// How far a result is from a pass.
fn severity(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Pass => 0,
        Outcome::Skipped => 1,
        Outcome::Inconclusive => 2,
        Outcome::Fail => 3,
    }
}

fn find<'a>(report: &'a Report, suite: &str, id: &str) -> Option<&'a CaseResult> {
    let suites = report.suites.iter().filter(|s| s.name == suite);
    suites.flat_map(|s| &s.results).find(|r| r.id == id)
}

/// A pass is always expected. Any other result is expected only when the baseline has the same
/// scenario with a result that is no better, and the run is not strict.
pub(super) fn expected(
    suite: &Suite,
    result: &CaseResult,
    baseline: Option<&Report>,
    strict: bool,
) -> bool {
    let known = || find(baseline?, &suite.name, &result.id);
    result.outcome == Outcome::Pass
        || !strict && known().is_some_and(|b| severity(result.outcome) <= severity(b.outcome))
}

pub(super) fn exit(report: &Report, baseline: Option<&Report>, strict: bool) -> Exit {
    if report.suites.is_empty() || report.suites.iter().any(|s| s.halted.is_some() || !s.ran()) {
        return Exit::Incomplete;
    }
    let as_expected = report
        .suites
        .iter()
        .all(|s| s.results.iter().all(|r| expected(s, r, baseline, strict)));
    if as_expected {
        Exit::AsExpected
    } else {
        Exit::Unexpected
    }
}

pub(super) fn compare(baseline: &Report, current: &Report) -> Comparison {
    let mut deltas = Vec::new();
    let mut warnings = Vec::new();
    for suite in &current.suites {
        let Some(old) = baseline.suites.iter().find(|s| s.name == suite.name) else {
            warnings.push(format!("The baseline has no {} results.", suite.name));
            continue;
        };
        for session in &suite.sessions {
            if let Some(before) = old.sessions.iter().find(|s| s.leg == session.leg)
                && before.version != session.version
            {
                warnings.push(format!(
                    "The {} session used {} in the baseline and uses {} now.",
                    session.leg, before.version, session.version
                ));
            }
        }
        if old.mixed != suite.mixed {
            let of = |suite: &Suite| {
                suite
                    .mixed
                    .map_or_else(|| "one order at a time".into(), |mixed| mixed.to_string())
            };
            warnings.push(format!(
                "The baseline ran {}, and this run {}.",
                of(old),
                of(suite)
            ));
        }
        let mut delta = |id: &str, change, before: Option<&CaseResult>, after| {
            deltas.push(Delta {
                suite: suite.name.clone(),
                id: id.to_owned(),
                change,
                before: before.map(State::from),
                after: Option::<&CaseResult>::map(after, State::from),
            });
        };
        for now in &suite.results {
            if suite.halted.is_some() && now.outcome == Outcome::Skipped {
                continue;
            }
            match old.results.iter().find(|r| r.id == now.id) {
                None => delta(&now.id, Change::Added, None, Some(now)),
                Some(before) => {
                    if let Some(change) = change(before, now) {
                        delta(&now.id, change, Some(before), Some(now));
                    }
                }
            }
        }
        for gone in &old.results {
            if !suite.results.iter().any(|r| r.id == gone.id) {
                delta(&gone.id, Change::Removed, Some(gone), None);
            }
        }
    }
    Comparison {
        baseline_started: baseline.started.clone(),
        baseline_tool: baseline.tool.clone(),
        warnings,
        deltas,
    }
}

fn change(before: &CaseResult, now: &CaseResult) -> Option<Change> {
    if severity(now.outcome) > severity(before.outcome) {
        Some(Change::Regressed)
    } else if now.outcome == Outcome::Pass
        && matches!(before.outcome, Outcome::Fail | Outcome::Inconclusive)
    {
        Some(Change::Fixed)
    } else if now.outcome != before.outcome || stable_text(before) != stable_text(now) {
        Some(Change::Changed)
    } else {
        None
    }
}

/// Tags whose values differ in each run: order and execution IDs, times and dates.
const VOLATILE: [u32; 12] = [11, 17, 19, 37, 41, 52, 60, 198, 379, 432, 526, 527];
/// A shorter ID can equal an ordinary value, for example a quantity.
const ID_MIN: usize = 4;

/// The reason and notes without the values that differ in each run. The transcript names them,
/// so this also covers IDs that the OMS makes.
fn stable_text(result: &CaseResult) -> Vec<String> {
    let mut ids: Vec<&str> = result
        .transcript
        .iter()
        .flat_map(|line| fields(&line.raw))
        .filter(|(tag, value)| tag.is_some_and(|t| VOLATILE.contains(&t)) && value.len() >= ID_MIN)
        .map(|(_, value)| value)
        .collect();
    ids.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    ids.dedup();
    std::iter::once(&result.reason)
        .chain(&result.notes)
        .map(|text| {
            ids.iter()
                .fold(text.clone(), |text, id| replace_word(&text, id))
        })
        .collect()
}

fn replace_word(text: &str, word: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let (head, tail) = (&rest[..at], &rest[at + word.len()..]);
        let joined = head
            .chars()
            .next_back()
            .or_else(|| out.chars().next_back())
            .is_some_and(char::is_alphanumeric)
            || tail.starts_with(char::is_alphanumeric);
        out.push_str(head);
        out.push_str(if joined { word } else { "<id>" });
        rest = tail;
    }
    out + rest
}

impl From<&CaseResult> for State {
    fn from(result: &CaseResult) -> Self {
        Self {
            outcome: result.outcome,
            reason: result.reason.clone(),
            notes: result.notes.clone(),
        }
    }
}

impl Comparison {
    fn describe(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "\nCompared with the baseline of {} ({})",
            self.baseline_started, self.baseline_tool
        );
        for warning in &self.warnings {
            let _ = writeln!(out, "  WARNING: {warning}");
        }
        if self.deltas.is_empty() {
            out.push_str("  No scenario changed.\n");
        }
        for (change, title) in [
            (Change::Regressed, "Worse than the baseline"),
            (Change::Fixed, "Newly fixed"),
            (Change::Changed, "Changed otherwise"),
            (Change::Added, "Not in the baseline"),
            (Change::Removed, "Only in the baseline"),
        ] {
            let deltas: Vec<_> = self.deltas.iter().filter(|d| d.change == change).collect();
            if deltas.is_empty() {
                continue;
            }
            let _ = writeln!(out, "  {title} ({}):", deltas.len());
            for delta in deltas {
                let outcome = |state: &Option<State>| {
                    state
                        .as_ref()
                        .map_or_else(|| "-".into(), |s| format!("{:?}", s.outcome))
                };
                let _ = writeln!(
                    out,
                    "    {} · {} -> {}",
                    printable(&delta.id),
                    outcome(&delta.before),
                    outcome(&delta.after)
                );
                if matches!(change, Change::Regressed | Change::Changed) {
                    for (label, state) in [("was", &delta.before), ("now", &delta.after)] {
                        for text in state.iter().flat_map(|s| {
                            std::iter::once(&s.reason)
                                .chain(&s.notes)
                                .filter(|t| !t.is_empty())
                        }) {
                            let _ = writeln!(out, "      {label}: {}", printable(text));
                        }
                    }
                }
            }
        }
    }
}

/// The run as text for a terminal or a CI log.
pub(super) fn describe(report: &Report, exit: Exit) -> String {
    let mut out = String::new();
    for suite in &report.suites {
        let _ = writeln!(out, "{}", suite.summary());
        for s in &suite.sessions {
            let _ = writeln!(out, "  {}: {} ({})", s.leg, printable(&s.name), s.version);
        }
        for r in suite.results.iter().filter(|r| r.outcome != Outcome::Pass) {
            let outcome = format!("{:?}", r.outcome).to_uppercase();
            let _ = writeln!(out, "  {outcome:<12} {} · {}", r.id, r.title);
            let _ = writeln!(out, "               {}", printable(&r.reason));
        }
        if let Some(reason) = &suite.halted {
            let _ = writeln!(out, "  CUT SHORT: {}", printable(reason));
        } else if !suite.ran() {
            out.push_str("  No scenario ran.\n");
        }
    }
    if let Some(comparison) = &report.comparison {
        comparison.describe(&mut out);
    }
    let _ = writeln!(
        out,
        "\nResult: {}",
        match exit {
            Exit::AsExpected if report.comparison.is_some() =>
                "as expected. No scenario is worse than the baseline.",
            Exit::AsExpected => "as expected. Each scenario passed.",
            Exit::Unexpected => "not as expected.",
            Exit::Incomplete => "incomplete. Do not use this run as a verdict.",
        }
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counterparty::suite_report::{Line, Session, junit};
    use Outcome::{Fail, Inconclusive, Pass, Skipped};

    fn case(id: &str, outcome: Outcome, reason: &str, raw: &str) -> CaseResult {
        CaseResult {
            id: id.into(),
            title: id.into(),
            outcome,
            reason: reason.into(),
            notes: vec![],
            transcript: vec![Line {
                leg: "client".into(),
                sent: true,
                ms: 0,
                raw: raw.into(),
            }],
        }
    }

    fn report(results: Vec<CaseResult>) -> Report {
        let suite = Suite {
            name: "s".into(),
            sessions: vec![Session {
                leg: "client".into(),
                name: "c".into(),
                version: "FIX.4.4".into(),
            }],
            mixed: None,
            halted: None,
            results,
        };
        Report::new(0, 0, vec![suite])
    }

    fn one(outcome: Outcome) -> Report {
        // A pass beside it, so "nothing ran" does not hide the rule under test.
        report(vec![case("a", outcome, "", ""), case("p", Pass, "", "")])
    }

    fn changes(before: &Report, now: &Report) -> Vec<(String, Change)> {
        let deltas = compare(before, now).deltas;
        deltas.into_iter().map(|d| (d.id, d.change)).collect()
    }

    /// Every pair of outcomes, with and without strict. The table is the whole contract.
    #[test]
    fn exit_code_for_each_baseline_and_outcome() {
        use Exit::{AsExpected as Ok, Unexpected as Bad};
        for (before, now, exit_code) in [
            (None, Pass, Ok),
            (None, Skipped, Bad),
            (None, Inconclusive, Bad),
            (None, Fail, Bad),
            (Some(Pass), Pass, Ok),
            (Some(Pass), Skipped, Bad),
            (Some(Pass), Inconclusive, Bad),
            (Some(Pass), Fail, Bad),
            (Some(Skipped), Pass, Ok),
            (Some(Skipped), Skipped, Ok),
            (Some(Skipped), Inconclusive, Bad),
            (Some(Skipped), Fail, Bad),
            (Some(Inconclusive), Pass, Ok),
            (Some(Inconclusive), Skipped, Ok),
            (Some(Inconclusive), Inconclusive, Ok),
            (Some(Inconclusive), Fail, Bad),
            (Some(Fail), Pass, Ok),
            (Some(Fail), Skipped, Ok),
            (Some(Fail), Inconclusive, Ok),
            (Some(Fail), Fail, Ok),
        ] {
            let base = before.map(one);
            let current = one(now);
            assert_eq!(
                exit(&current, base.as_ref(), false),
                exit_code,
                "{before:?} -> {now:?}"
            );
            let strict_code = if now == Pass { Ok } else { Bad };
            assert_eq!(
                exit(&current, base.as_ref(), true),
                strict_code,
                "strict {before:?} -> {now:?}"
            );
            // JUnit agrees with the exit code, and a worse result is always in the list.
            for (strict, code) in [(false, exit_code), (true, strict_code)] {
                let xml = junit(&current, |s, r| expected(s, r, base.as_ref(), strict));
                assert_eq!(
                    xml.contains("<failure") || xml.contains("<error"),
                    code == Bad,
                    "{xml}"
                );
            }
            if let Some(base) = &base {
                assert_eq!(
                    changes(base, &current).contains(&("a".into(), Change::Regressed)),
                    exit_code == Bad
                );
            }
        }
    }

    #[test]
    fn a_run_that_is_empty_or_cut_short_is_never_a_verdict() {
        let base = one(Pass);
        assert_eq!(
            exit(&Report::new(0, 0, vec![]), None, false),
            Exit::Incomplete
        );
        assert_eq!(exit(&report(vec![]), None, false), Exit::Incomplete);
        // The baseline knows the skip, but still nothing ran.
        let skipped = report(vec![case("a", Skipped, "", "")]);
        assert_eq!(exit(&skipped, Some(&skipped), false), Exit::Incomplete);
        let mut halted = one(Pass);
        halted.suites[0].halted = Some("Session lost.".into());
        assert_eq!(exit(&halted, Some(&base), false), Exit::Incomplete);
        // A second suite that did not run spoils the run.
        let mut two = one(Pass);
        two.suites.extend(skipped.suites.clone());
        assert_eq!(exit(&two, None, false), Exit::Incomplete);
        for run in [&halted, &skipped] {
            let xml = junit(run, |s, r| expected(s, r, Some(run), false));
            assert!(xml.contains("errors=\"1\""), "{xml}");
            assert!(describe(run, Exit::Incomplete).contains("incomplete"));
        }
    }

    #[test]
    fn a_new_failing_scenario_is_not_a_known_failure() {
        let base = report(vec![case("p", Pass, "", ""), case("gone", Pass, "", "")]);
        let bad = report(vec![case("p", Pass, "", ""), case("new", Fail, "x", "")]);
        assert_eq!(exit(&bad, Some(&base), false), Exit::Unexpected);
        assert_eq!(
            changes(&base, &bad),
            [
                ("new".into(), Change::Added),
                ("gone".into(), Change::Removed)
            ]
        );
        let good = report(vec![case("p", Pass, "", ""), case("new", Pass, "", "")]);
        assert_eq!(exit(&good, Some(&base), false), Exit::AsExpected);
    }

    #[test]
    fn a_reason_counts_as_changed_only_when_more_than_ids_differ() {
        let before = report(vec![case(
            "a",
            Fail,
            "Unexpected 35=8 39=0 11=FT1-0-C1 on the client leg. Got \"OMS-77\", expected FT1-0-C1.",
            "35=D|11=FT1-0-C1|37=OMS-77|38=100|",
        )]);
        let same = report(vec![case(
            "a",
            Fail,
            "Unexpected 35=8 39=0 11=FT2-0-C1 on the client leg. Got \"OMS-90\", expected FT2-0-C1.",
            "35=D|11=FT2-0-C1|37=OMS-90|38=100|",
        )]);
        assert_eq!(changes(&before, &same), []);
        let other = report(vec![case(
            "a",
            Fail,
            "Unexpected 35=8 39=4 11=FT2-0-C1 on the client leg. Got \"OMS-90\", expected FT2-0-C1.",
            "35=D|11=FT2-0-C1|37=OMS-90|38=100|",
        )]);
        assert_eq!(changes(&before, &other), [("a".into(), Change::Changed)]);
        assert_eq!(exit(&other, Some(&before), false), Exit::AsExpected);
        let mut noted = same.clone();
        noted.suites[0].results[0].notes.push("New note".into());
        assert_eq!(changes(&before, &noted), [("a".into(), Change::Changed)]);
        // Part of a longer value is not the ID, and a short ID can be an ordinary value.
        assert_eq!(replace_word("1000 x1000 1000", "1000"), "<id> x1000 <id>");
        let quantity = |text| report(vec![case("a", Fail, text, "11=100|")]);
        assert_eq!(
            changes(&quantity("38=100"), &quantity("38=90")),
            [("a".into(), Change::Changed)]
        );
    }

    #[test]
    fn peer_text_cannot_break_the_xml_or_the_terminal() {
        let run = report(vec![case("a", Fail, "<b> & \"q\" \u{1b}[2J", "")]);
        let xml = junit(&run, |_, _| false);
        assert!(
            xml.contains("message=\"Fail: &lt;b&gt; &amp; &quot;q&quot; \u{fffd}[2J\""),
            "{xml}"
        );
        assert!(!describe(&run, Exit::Unexpected).contains('\u{1b}'));
    }
}
