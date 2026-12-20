//! Per-step SLA verdicts for Step Ladder runs and the maximum sustained rate that they show.

use serde::{Deserialize, Serialize};

use super::config::{LoadConfig, ScheduleKind, SlaTargets};
use super::metrics::{StepSummary, fmt_us};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepVerdict {
    Pass,
    Fail,
    /// An open-loop step missed its rate while the peer drained TCP: FIXTester could not
    /// send fast enough, so the step measured the load generator, not the OMS.
    GeneratorLimited,
}

impl StepVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::GeneratorLimited => "GENERATOR",
        }
    }
}

/// DMA p99 of one ladder step. `None` means that the step has no samples for that path.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepDma {
    pub forward_p99_us: Option<u64>,
    pub ack_return_p99_us: Option<u64>,
    pub fill_return_p99_us: Option<u64>,
    pub combined_p99_us: Option<u64>,
}

/// The wait after a step for its orders to drain, when Drain between steps is on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StepDrain {
    /// Time from the end of the step until it drained, or the drain limit.
    pub secs: f64,
    /// Orders of the step that had no reply, or a DMA hop in flight, at the drain limit.
    pub open_orders: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Capacity {
    /// Target rate of the last step before the first step that did not pass.
    pub max_rate_per_sec: Option<u64>,
    /// True when a step failed its limits: the OMS limit is below that step's rate.
    pub limit_found: bool,
    pub summary: String,
}

/// True when a ladder run gives each step a verdict: a per-step limit is set, or each step drains.
pub fn judges_steps(config: &LoadConfig) -> bool {
    let drains =
        matches!(config.schedule, ScheduleKind::StepLadder { drain_secs, .. } if drain_secs > 0.0);
    judges(&config.sla, drains)
}

fn judges(sla: &SlaTargets, drains: bool) -> bool {
    !latency_limits(sla).is_empty()
        || sla.max_reject_pct.is_some()
        || sla.min_sustained_rate_pct.is_some()
        || drains
}

/// Sets `verdict` and `failures` on each step and finds the highest rate that every
/// step up to it sustained. Returns `None` when no per-step limit is configured.
pub fn evaluate(sla: &SlaTargets, steps: &mut [StepSummary], open_loop: bool) -> Option<Capacity> {
    let limits = latency_limits(sla);
    if !judges(sla, steps.iter().any(|s| s.drain.is_some())) {
        return None;
    }
    for step in steps.iter_mut() {
        step.failures = failures(sla, step);
        // Open-loop sends wait only for the socket. With no backpressure, a missed rate is
        // FIXTester's own limit. A closed-loop run waits for OMS replies by design.
        // Orders that never drained mean that the OMS did not answer, whatever the send rate was.
        let lagged = open_loop
            && step.backpressure_events == 0
            && step.drain.as_ref().is_none_or(|d| d.open_orders == 0)
            && rate_pct(sla, step).is_some_and(|(pct, min)| pct < min);
        step.verdict = Some(if lagged {
            StepVerdict::GeneratorLimited
        } else if step.failures.is_empty() {
            StepVerdict::Pass
        } else {
            StepVerdict::Fail
        });
    }
    let stop = steps
        .iter()
        .position(|s| s.verdict != Some(StepVerdict::Pass));
    let max = steps[..stop.unwrap_or(steps.len())]
        .last()
        .map(|s| s.target_rate);
    let label = if limits.is_empty() {
        "no latency limit".to_owned()
    } else {
        limits
            .iter()
            .map(|(name, limit)| format!("{name} p99 ≤ {}", fmt_us(*limit)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (summary, limit_found) = match stop.map(|i| &steps[i]) {
        None => (
            format!(
                "Max sustained rate: ≥ {} ord/s ({label}). Every step passed. Raise End Rate to find the limit.",
                max?
            ),
            false,
        ),
        Some(s) if s.verdict == Some(StepVerdict::GeneratorLimited) => (
            format!(
                "Max sustained rate: {} ({label}). FIXTester fell behind its schedule at step {} ({} ord/s), so the OMS limit was not reached. Add initiators or use a faster host.",
                max.map_or_else(|| "unknown".into(), |r| format!("≥ {r} ord/s")),
                s.step_index,
                s.target_rate
            ),
            false,
        ),
        Some(s) => (
            format!(
                "Max sustained rate: {} ({label}). Step {} ({} ord/s) failed: {}.",
                max.map_or_else(|| "none".into(), |r| format!("{r} ord/s")),
                s.step_index,
                s.target_rate,
                s.failures.join("; ")
            ),
            true,
        ),
    };
    Some(Capacity {
        max_rate_per_sec: max,
        limit_found,
        summary,
    })
}

fn latency_limits(sla: &SlaTargets) -> Vec<(&'static str, u64)> {
    [
        ("Ack", sla.max_p99_ack_us),
        ("DMA forward", sla.dma_forward_p99_us),
        ("DMA Ack return", sla.dma_ack_p99_us),
        ("DMA fill return", sla.dma_fill_p99_us),
        ("DMA forward + Ack return", sla.dma_combined_p99_us),
    ]
    .into_iter()
    .filter_map(|(name, limit)| limit.map(|l| (name, l)))
    .collect()
}

#[allow(clippy::cast_precision_loss)]
fn failures(sla: &SlaTargets, step: &StepSummary) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(drain) = &step.drain
        && drain.open_orders > 0
    {
        out.push(format!(
            "{} orders did not drain in {:.1} s",
            drain.open_orders, drain.secs
        ));
    }
    let mut check = |name: &str, actual: Option<u64>, limit: u64| match actual {
        None => out.push(format!("{name} p99 has no samples")),
        Some(us) if us > limit => {
            out.push(format!("{name} p99 {} > {}", fmt_us(us), fmt_us(limit)));
        }
        Some(_) => {}
    };
    if let Some(limit) = sla.max_p99_ack_us {
        check("Ack", (step.p99_us > 0).then_some(step.p99_us), limit);
    }
    if let Some(dma) = &step.dma {
        for (name, actual, limit) in [
            ("DMA forward", dma.forward_p99_us, sla.dma_forward_p99_us),
            ("DMA Ack return", dma.ack_return_p99_us, sla.dma_ack_p99_us),
            (
                "DMA fill return",
                dma.fill_return_p99_us,
                sla.dma_fill_p99_us,
            ),
            (
                "DMA forward + Ack return",
                dma.combined_p99_us,
                sla.dma_combined_p99_us,
            ),
        ] {
            if let Some(limit) = limit {
                check(name, actual, limit);
            }
        }
    }
    if let Some(max) = sla.max_reject_pct
        && step.orders_sent > 0
    {
        let pct = step.rejects as f64 * 100.0 / step.orders_sent as f64;
        if pct > max {
            out.push(format!("Rejects {pct:.2}% > {max:.2}%"));
        }
    }
    if let Some((pct, min)) = rate_pct(sla, step)
        && pct < min
    {
        out.push(format!("Rate {pct:.1}% of target < {min:.1}%"));
    }
    out
}

/// Achieved rate as a percentage of target, with the configured minimum.
#[allow(clippy::cast_precision_loss)]
fn rate_pct(sla: &SlaTargets, step: &StepSummary) -> Option<(f64, f64)> {
    let min = sla.min_sustained_rate_pct?;
    (step.target_rate > 0).then(|| (step.achieved_rate * 100.0 / step.target_rate as f64, min))
}

/// Column headers and formatted cells of the Capacity Ladder table.
pub fn table(steps: &[StepSummary]) -> (Vec<&'static str>, Vec<Vec<String>>) {
    let dma = steps.iter().any(|s| s.dma.is_some());
    let drains = steps.iter().any(|s| s.drain.is_some());
    let mut head = vec![
        "Step",
        "Target/s",
        "Achieved/s",
        "Sent",
        "Ack p50",
        "Ack p99",
    ];
    if dma {
        head.extend(["Fwd p99", "Ack ret p99", "Fwd+Ack p99", "Fill ret p99"]);
    }
    head.extend(["Rejects", "Slips", "Max drift", "TCP backpressure"]);
    if drains {
        head.push("Drain");
    }
    head.extend(["Verdict", "Reason"]);
    let us = |v: Option<u64>| v.filter(|&v| v > 0).map_or_else(|| "—".into(), fmt_us);
    let rows = steps
        .iter()
        .map(|s| {
            let mut row = vec![
                s.step_index.to_string(),
                s.target_rate.to_string(),
                format!("{:.0}", s.achieved_rate),
                s.orders_sent.to_string(),
                us(Some(s.p50_us)),
                us(Some(s.p99_us)),
            ];
            if dma {
                let d = s.dma.clone().unwrap_or_default();
                row.extend(
                    [
                        d.forward_p99_us,
                        d.ack_return_p99_us,
                        d.combined_p99_us,
                        d.fill_return_p99_us,
                    ]
                    .map(us),
                );
            }
            row.extend([
                s.rejects.to_string(),
                s.pacing_slips.to_string(),
                us(Some(s.max_pacing_drift_us)),
                s.backpressure_events.to_string(),
            ]);
            if drains {
                row.push(
                    s.drain
                        .as_ref()
                        .map_or_else(|| "—".into(), |d| format!("{:.2} s", d.secs)),
                );
            }
            row.extend([
                s.verdict.map_or("—", StepVerdict::label).into(),
                s.failures.join("; "),
            ]);
            row
        })
        .collect();
    (head, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(index: usize, rate: u64, ack_p99_us: u64) -> StepSummary {
        StepSummary {
            step_index: index,
            target_rate: rate,
            #[allow(clippy::cast_precision_loss)]
            achieved_rate: rate as f64,
            orders_sent: rate,
            p50_us: ack_p99_us / 2,
            p99_us: ack_p99_us,
            p99_9_us: ack_p99_us,
            ..StepSummary::default()
        }
    }

    fn ack_limit(us: u64) -> SlaTargets {
        SlaTargets {
            max_p99_ack_us: Some(us),
            min_sustained_rate_pct: Some(95.0),
            max_reject_pct: Some(1.0),
            ..SlaTargets::default()
        }
    }

    fn verdicts(steps: &[StepSummary]) -> Vec<Option<StepVerdict>> {
        steps.iter().map(|s| s.verdict).collect()
    }

    #[test]
    fn max_rate_is_the_last_step_before_the_first_failure() {
        let mut steps = vec![step(1, 100, 400), step(2, 200, 900), step(3, 300, 4_000)];
        steps.push(step(4, 400, 500)); // A lucky pass after the knee does not count.
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(cap.max_rate_per_sec, Some(200));
        assert!(cap.limit_found);
        assert_eq!(
            verdicts(&steps),
            [
                StepVerdict::Pass,
                StepVerdict::Pass,
                StepVerdict::Fail,
                StepVerdict::Pass
            ]
            .map(Some)
        );
        assert_eq!(steps[2].failures, ["Ack p99 4.00 ms > 1.00 ms"]);
        assert_eq!(
            cap.summary,
            "Max sustained rate: 200 ord/s (Ack p99 ≤ 1.00 ms). Step 3 (300 ord/s) failed: Ack p99 4.00 ms > 1.00 ms."
        );
    }

    #[test]
    fn every_step_passing_reports_a_lower_bound_without_a_limit() {
        let mut steps = vec![step(1, 100, 400), step(2, 200, 500)];
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(cap.max_rate_per_sec, Some(200));
        assert!(!cap.limit_found);
        assert!(
            cap.summary.starts_with("Max sustained rate: ≥ 200 ord/s"),
            "{}",
            cap.summary
        );
    }

    #[test]
    fn first_step_failure_reports_no_sustained_rate() {
        let mut steps = vec![step(1, 100, 5_000), step(2, 200, 5_000)];
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(cap.max_rate_per_sec, None);
        assert!(cap.limit_found);
        assert!(
            cap.summary.starts_with("Max sustained rate: none"),
            "{}",
            cap.summary
        );
    }

    #[test]
    fn rate_shortfall_and_rejects_fail_a_step() {
        let mut steps = vec![step(1, 100, 400), step(2, 200, 400), step(3, 300, 400)];
        steps[1].achieved_rate = 150.0;
        steps[2].rejects = 30;
        evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(steps[1].failures, ["Rate 75.0% of target < 95.0%"]);
        assert_eq!(steps[2].failures, ["Rejects 10.00% > 1.00%"]);
    }

    #[test]
    fn missed_rate_without_backpressure_is_not_an_oms_limit() {
        let mut steps = vec![step(1, 100, 400), step(2, 200, 4_000)];
        steps[1].achieved_rate = 150.0;
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(steps[1].verdict, Some(StepVerdict::GeneratorLimited));
        assert_eq!(cap.max_rate_per_sec, Some(100));
        assert!(!cap.limit_found);
        assert!(
            cap.summary.contains("OMS limit was not reached"),
            "{}",
            cap.summary
        );
    }

    #[test]
    fn missed_rate_with_backpressure_or_closed_loop_is_an_oms_failure() {
        for (backpressure, open_loop) in [(1, true), (0, false)] {
            let mut steps = vec![step(1, 100, 400), step(2, 200, 400)];
            steps[1].achieved_rate = 150.0;
            steps[1].backpressure_events = backpressure;
            let cap = evaluate(&ack_limit(1_000), &mut steps, open_loop).unwrap();
            assert_eq!(steps[1].verdict, Some(StepVerdict::Fail));
            assert!(cap.limit_found);
        }
    }

    #[test]
    fn late_sends_that_still_meet_the_rate_do_not_mark_generator_lag() {
        let mut steps = vec![step(1, 100, 400), step(2, 200, 4_000)];
        for s in &mut steps {
            s.pacing_slips = 40;
            s.max_pacing_drift_us = 25_000;
        }
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(
            verdicts(&steps),
            [StepVerdict::Pass, StepVerdict::Fail].map(Some)
        );
        assert!(cap.limit_found);
    }

    #[test]
    fn values_exactly_at_each_limit_pass() {
        let mut steps = vec![step(1, 100, 1_000)];
        steps[0].achieved_rate = 95.0;
        steps[0].rejects = 1;
        evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(
            steps[0].verdict,
            Some(StepVerdict::Pass),
            "{:?}",
            steps[0].failures
        );
    }

    #[test]
    fn a_rate_or_reject_limit_alone_still_gives_a_verdict() {
        for sla in [
            SlaTargets {
                min_sustained_rate_pct: Some(90.0),
                ..SlaTargets::default()
            },
            SlaTargets {
                max_reject_pct: Some(1.0),
                ..SlaTargets::default()
            },
        ] {
            let mut steps = vec![step(1, 100, 400)];
            let cap = evaluate(&sla, &mut steps, true).unwrap();
            assert!(
                cap.summary.contains("(no latency limit)"),
                "{}",
                cap.summary
            );
        }
    }

    #[test]
    fn dma_limits_check_each_path_and_fail_missing_samples() {
        let sla = SlaTargets {
            dma_forward_p99_us: Some(100),
            dma_ack_p99_us: Some(100),
            dma_fill_p99_us: Some(100),
            dma_combined_p99_us: Some(150),
            ..SlaTargets::default()
        };
        let mut steps = vec![step(1, 100, 0), step(2, 200, 0)];
        steps[0].dma = Some(StepDma {
            forward_p99_us: Some(90),
            ack_return_p99_us: Some(40),
            fill_return_p99_us: Some(60),
            combined_p99_us: Some(130),
        });
        steps[1].dma = Some(StepDma {
            forward_p99_us: Some(120),
            ack_return_p99_us: None,
            fill_return_p99_us: Some(60),
            combined_p99_us: Some(160),
        });
        let cap = evaluate(&sla, &mut steps, true).unwrap();
        assert_eq!(steps[0].verdict, Some(StepVerdict::Pass));
        assert_eq!(
            steps[1].failures,
            [
                "DMA forward p99 120 µs > 100 µs",
                "DMA Ack return p99 has no samples",
                "DMA forward + Ack return p99 160 µs > 150 µs",
            ]
        );
        assert_eq!(cap.max_rate_per_sec, Some(100));
        assert!(cap.summary.contains(
            "DMA forward p99 ≤ 100 µs, DMA Ack return p99 ≤ 100 µs, DMA fill return p99 ≤ 100 µs, DMA forward + Ack return p99 ≤ 150 µs"
        ));
    }

    #[test]
    fn ack_limit_without_acks_fails_the_step_with_or_without_dma() {
        let sla = SlaTargets {
            max_p99_ack_us: Some(1_000),
            ..SlaTargets::default()
        };
        let mut plain = vec![step(1, 100, 0)];
        evaluate(&sla, &mut plain, true).unwrap();
        assert_eq!(plain[0].failures, ["Ack p99 has no samples"]);
        assert_eq!(plain[0].verdict, Some(StepVerdict::Fail));
        let mut dma = vec![step(1, 100, 0)];
        dma[0].dma = Some(StepDma::default());
        evaluate(&sla, &mut dma, true).unwrap();
        assert_eq!(dma[0].failures, ["Ack p99 has no samples"]);
    }

    #[test]
    fn no_per_step_limit_gives_no_verdict() {
        let sla = SlaTargets {
            max_unacked: Some(0),
            ..SlaTargets::default()
        };
        let mut steps = vec![step(1, 100, 400)];
        assert_eq!(evaluate(&sla, &mut steps, true), None);
        assert_eq!(steps[0].verdict, None);
    }

    #[test]
    fn table_adds_dma_columns_only_for_dma_steps() {
        let mut steps = vec![step(1, 100, 400)];
        let (head, rows) = table(&steps);
        assert!(!head.contains(&"Fwd p99"));
        assert_eq!(head.len(), rows[0].len());
        steps[0].dma = Some(StepDma {
            forward_p99_us: Some(90),
            ..StepDma::default()
        });
        evaluate(&ack_limit(1_000), &mut steps, true);
        let (head, rows) = table(&steps);
        let cell = |name| rows[0][head.iter().position(|h| *h == name).unwrap()].clone();
        assert_eq!(head.len(), rows[0].len());
        assert_eq!(cell("Fwd p99"), "90 µs");
        assert_eq!(cell("Ack ret p99"), "—");
        assert_eq!(cell("Verdict"), "PASS");
    }

    fn drained(mut s: StepSummary, secs: f64, open_orders: u64) -> StepSummary {
        s.drain = Some(StepDrain { secs, open_orders });
        s
    }

    #[test]
    fn a_step_that_does_not_drain_fails_even_when_its_latency_passes() {
        let mut steps = vec![
            drained(step(1, 100, 400), 0.25, 0),
            drained(step(2, 200, 400), 5.0, 12),
        ];
        let cap = evaluate(&ack_limit(1_000), &mut steps, true).unwrap();
        assert_eq!(
            verdicts(&steps),
            vec![Some(StepVerdict::Pass), Some(StepVerdict::Fail)]
        );
        assert_eq!(steps[1].failures, vec!["12 orders did not drain in 5.0 s"]);
        assert_eq!((cap.max_rate_per_sec, cap.limit_found), (Some(100), true));
    }

    #[test]
    fn undrained_orders_make_a_missed_rate_an_oms_failure_not_generator_lag() {
        let mut slow = drained(step(1, 100, 400), 5.0, 3);
        slow.achieved_rate = 50.0;
        let mut steps = vec![slow];
        evaluate(&ack_limit(1_000), &mut steps, true);
        assert_eq!(steps[0].verdict, Some(StepVerdict::Fail));
    }

    #[test]
    fn drain_alone_gives_a_verdict_without_sla_limits() {
        let mut steps = vec![
            drained(step(1, 100, 400), 1.0, 0),
            drained(step(2, 200, 400), 2.0, 1),
        ];
        let cap = evaluate(&SlaTargets::default(), &mut steps, true).unwrap();
        assert_eq!(cap.max_rate_per_sec, Some(100));
        assert!(
            cap.summary
                .starts_with("Max sustained rate: 100 ord/s (no latency limit). Step 2")
        );
    }

    #[test]
    fn table_adds_the_drain_column_only_when_steps_drained() {
        let mut steps = vec![step(1, 100, 400)];
        assert!(!table(&steps).0.contains(&"Drain"));
        steps[0] = drained(step(1, 100, 400), 0.5, 0);
        let (head, rows) = table(&steps);
        assert_eq!(head.len(), rows[0].len());
        assert_eq!(
            rows[0][head.iter().position(|h| *h == "Drain").unwrap()],
            "0.50 s"
        );
    }

    #[test]
    fn reports_saved_before_step_verdicts_still_load() {
        let old = r#"{"step_index":1,"target_rate":100,"achieved_rate":99.0,"orders_sent":99,
            "p50_us":10,"p99_us":20,"p99_9_us":30,"rejects":0}"#;
        let s: StepSummary = serde_json::from_str(old).unwrap();
        assert_eq!(
            (s.pacing_slips, s.verdict, s.dma, s.drain),
            (0, None, None, None)
        );
    }
}
