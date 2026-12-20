//! HdrHistogram-backed latency recording, quantile extraction, time-series,
//! capacity ladder stats, and automated trading-system anomaly detection.

use std::collections::BTreeMap;

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use super::config::{LoadConfig, ScheduleKind, SlaTargets};

pub(super) const MAX_HIST_US: u64 = 600_000_000; // 10 minutes in microseconds
const HIST_SIGFIGS: u8 = 3;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Quantiles {
    pub count: u64,
    pub min_us: u64,
    pub mean_us: f64,
    pub stddev_us: f64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub p99_9_us: u64,
    pub p99_99_us: u64,
    pub max_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistogramBucket {
    pub label: String,
    pub lower_us: u64,
    pub upper_us: u64,
    pub count: u64,
    pub pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailPoint {
    pub percentile: f64,
    pub label: String,
    pub service_us: u64,
    pub corrected_us: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimeSeriesPoint {
    pub second: u64,
    pub tx_orders: u64,
    pub tx_replaces: u64,
    pub tx_cancels: u64,
    pub rx_acks: u64,
    #[serde(default)]
    pub timed_acks: u64,
    pub rx_fills: u64,
    pub rx_rejects: u64,
    pub inflight: u64,
    pub p50_us: u64,
    pub p99_us: u64,
    pub p99_9_us: u64,
    pub target_rate: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StepSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_sent_ms: Option<u64>,
    pub step_index: usize,
    pub target_rate: u64,
    pub achieved_rate: f64,
    pub orders_sent: u64,
    pub p50_us: u64,
    pub p99_us: u64,
    pub p99_9_us: u64,
    pub rejects: u64,
    #[serde(default)]
    pub pacing_slips: u64,
    #[serde(default)]
    pub max_pacing_drift_us: u64,
    #[serde(default)]
    pub backpressure_events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dma: Option<super::capacity::StepDma>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<super::capacity::StepDrain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<super::capacity::StepVerdict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

impl StepSummary {
    /// Adds the same step from another initiator. Rates and counts add; latencies keep the worst.
    pub(super) fn absorb(&mut self, other: &Self) {
        self.first_sent_ms = self
            .first_sent_ms
            .into_iter()
            .chain(other.first_sent_ms)
            .min();
        self.target_rate = self.target_rate.saturating_add(other.target_rate);
        self.achieved_rate += other.achieved_rate;
        self.orders_sent = self.orders_sent.saturating_add(other.orders_sent);
        self.p50_us = self.p50_us.max(other.p50_us);
        self.p99_us = self.p99_us.max(other.p99_us);
        self.p99_9_us = self.p99_9_us.max(other.p99_9_us);
        self.rejects = self.rejects.saturating_add(other.rejects);
        self.pacing_slips = self.pacing_slips.saturating_add(other.pacing_slips);
        self.max_pacing_drift_us = self.max_pacing_drift_us.max(other.max_pacing_drift_us);
        self.backpressure_events = self
            .backpressure_events
            .saturating_add(other.backpressure_events);
        if let Some(theirs) = &other.drain {
            let mine = self.drain.get_or_insert_with(Default::default);
            mine.secs = mine.secs.max(theirs.secs);
            mine.open_orders = mine.open_orders.saturating_add(theirs.open_orders);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrderFunnel {
    pub orders_sent: u64,
    pub warmup_orders: u64,
    pub acked: u64,
    pub replaces_sent: u64,
    pub replaces_acked: u64,
    pub cancels_sent: u64,
    pub cancels_acked: u64,
    pub partial_fills: u64,
    pub full_fills: u64,
    pub rejected: u64,
    pub unacked_or_orphan: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStats {
    pub profile_id: i64,
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub fix_version: String,
    #[serde(default)]
    pub sender_comp_id: String,
    #[serde(default)]
    pub target_comp_id: String,
    pub tx_msgs: u64,
    pub rx_msgs: u64,
    pub orders_sent: u64,
    pub orders_received: u64,
    pub acks: u64,
    pub partial_fills: u64,
    pub full_fills: u64,
    pub replaces: u64,
    pub cancels: u64,
    pub rejects: u64,
    pub backpressure_events: u64,
    pub max_write_stall_us: u64,
    pub pacing_slips: u64,
    pub max_pacing_drift_us: u64,
    pub seq_gaps: u64,
    pub disconnects: u64,
    pub unacked: u64,
    pub error: Option<String>,
}

impl SessionStats {
    pub(super) fn for_profile(saved: &crate::store::SavedProfile) -> Self {
        let profile = &saved.profile;
        Self {
            profile_id: saved.id,
            name: profile.name.clone(),
            role: match profile.role {
                fix_session::Role::Initiator => "initiator",
                fix_session::Role::Acceptor => "acceptor",
            }
            .into(),
            fix_version: profile.version.begin_string().into(),
            sender_comp_id: profile.sender.clone(),
            target_comp_id: profile.target.clone(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WarningSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkWarning {
    pub severity: WarningSeverity,
    pub code: String,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlaCheck {
    pub name: String,
    pub target: String,
    pub actual: String,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_origin_ms: Option<u64>,
    #[serde(default)]
    pub series_secs: f64,
    pub id: String,
    pub name: String,
    pub started_ms: u64,
    pub duration_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_secs: Option<f64>,
    pub steady_secs: f64,
    pub status: String,
    pub sla_passed: bool,
    pub sla_checks: Vec<SlaCheck>,
    pub config: LoadConfig,
    pub sustained_orders_per_sec: f64,
    pub peak_orders_per_sec: u64,
    pub total_tx_msgs: u64,
    pub total_rx_msgs: u64,
    pub funnel: OrderFunnel,
    pub ack_service: Quantiles,
    pub ack_corrected: Quantiles,
    pub first_fill: Quantiles,
    pub full_fill: Quantiles,
    pub replace_ack: Quantiles,
    pub cancel_ack: Quantiles,
    pub ack_histogram: Vec<HistogramBucket>,
    pub tail_curve: Vec<TailPoint>,
    pub time_series: Vec<TimeSeriesPoint>,
    pub capacity_ladder: Vec<StepSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<super::capacity::Capacity>,
    pub sessions: Vec<SessionStats>,
    pub reject_reasons: BTreeMap<String, u64>,
    pub warnings: Vec<BenchmarkWarning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dma: Option<super::dma::DmaReport>,
}

impl BenchmarkReport {
    /// Total time from first message sent to last response received.
    /// `None` for legacy reports: wall `duration_secs` includes idle drain, so it
    /// must not be compared with drain-excluded totals.
    pub fn total_test_secs(&self) -> Option<f64> {
        self.completion_secs
    }

    /// Canonical key identifying the test system (sorted session profiles and roles).
    pub fn system_key(&self) -> Vec<(i64, String)> {
        let mut key: Vec<(i64, String)> = self
            .sessions
            .iter()
            .map(|s| (s.profile_id, s.role.clone()))
            .collect();
        key.sort();
        key.dedup();
        key
    }

    pub fn same_workload(&self, other: &Self) -> bool {
        self.config.dma == other.config.dma && self.config.schedule == other.config.schedule
    }

    pub fn has_intervals(&self) -> bool {
        self.measurement_version == Some(super::measurements::VERSION)
            && self.series_origin_ms.is_some()
            && !self.time_series.is_empty()
    }

    /// Human-readable label for the test system's sessions.
    pub fn system_label(&self) -> String {
        let names: Vec<&str> = self.sessions.iter().map(|s| s.name.as_str()).collect();
        if names.is_empty() {
            self.name.clone()
        } else {
            names.join(" · ")
        }
    }

    pub fn lifecycle(&self) -> Vec<(&'static str, &Quantiles)> {
        let mut rows = vec![
            ("New → Ack (Service)", &self.ack_service),
            ("New → Ack (Scheduled)", &self.ack_corrected),
            ("New → First Fill", &self.first_fill),
            ("New → Full Fill", &self.full_fill),
        ];
        if self.dma.is_none() {
            rows.extend([
                ("Replace → Ack", &self.replace_ack),
                ("Cancel → Ack", &self.cancel_ack),
            ]);
        }
        rows
    }
}

impl Quantiles {
    pub fn display(&self, us: u64, minimum: u64) -> String {
        if self.count < minimum {
            "—".into()
        } else {
            fmt_us(us)
        }
    }

    pub fn tail(&self) -> [(u64, u64); 7] {
        [
            (self.p50_us, 2),
            (self.p90_us, 10),
            (self.p95_us, 20),
            (self.p99_us, 100),
            (self.p99_9_us, 1000),
            (self.p99_99_us, 10_000),
            (self.max_us, 1),
        ]
    }
}

/// Pre-allocated HdrHistogram bundle for a single load worker (zero hot-path allocs).
pub struct WorkerHistograms {
    pub ack_service: Histogram<u64>,
    pub ack_corrected: Histogram<u64>,
    pub first_fill: Histogram<u64>,
    pub full_fill: Histogram<u64>,
    pub replace_ack: Histogram<u64>,
    pub cancel_ack: Histogram<u64>,
}

impl std::fmt::Debug for WorkerHistograms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHistograms")
            .field("ack_service_len", &self.ack_service.len())
            .field("full_fill_len", &self.full_fill.len())
            .finish_non_exhaustive()
    }
}

impl WorkerHistograms {
    pub fn new() -> crate::Result<Self> {
        Ok(Self {
            ack_service: new_hist()?,
            ack_corrected: new_hist()?,
            first_fill: new_hist()?,
            full_fill: new_hist()?,
            replace_ack: new_hist()?,
            cancel_ack: new_hist()?,
        })
    }

    pub fn merge_from(&mut self, other: &Self) {
        let _ = self.ack_service.add(&other.ack_service);
        let _ = self.ack_corrected.add(&other.ack_corrected);
        let _ = self.first_fill.add(&other.first_fill);
        let _ = self.full_fill.add(&other.full_fill);
        let _ = self.replace_ack.add(&other.replace_ack);
        let _ = self.cancel_ack.add(&other.cancel_ack);
    }
}

pub fn new_hist() -> crate::Result<Histogram<u64>> {
    Histogram::new_with_bounds(1, MAX_HIST_US, HIST_SIGFIGS)
        .map_err(|err| crate::invalid(format!("Failed to initialize HdrHistogram: {err}")))
}

pub fn record_us(hist: &mut Histogram<u64>, us: u64) {
    let clamped = us.clamp(1, MAX_HIST_US);
    let _ = hist.record(clamped);
}

pub fn extract_quantiles(hist: &Histogram<u64>) -> Quantiles {
    if hist.is_empty() {
        return Quantiles::default();
    }
    Quantiles {
        count: hist.len(),
        min_us: hist.min(),
        mean_us: hist.mean(),
        stddev_us: hist.stdev(),
        p50_us: hist.value_at_quantile(0.50),
        p90_us: hist.value_at_quantile(0.90),
        p95_us: hist.value_at_quantile(0.95),
        p99_us: hist.value_at_quantile(0.99),
        p99_9_us: hist.value_at_quantile(0.999),
        p99_99_us: hist.value_at_quantile(0.9999),
        max_us: hist.max(),
    }
}

/// Builds log-spaced microsecond buckets for the Latency Distribution Histogram chart.
pub fn build_log_buckets(hist: &Histogram<u64>) -> Vec<HistogramBucket> {
    const EDGES: &[(u64, u64, &str)] = &[
        (0, 50, "<50µs"),
        (50, 100, "50–100µs"),
        (100, 250, "100–250µs"),
        (250, 500, "250–500µs"),
        (500, 1_000, "0.5–1ms"),
        (1_000, 2_000, "1–2ms"),
        (2_000, 5_000, "2–5ms"),
        (5_000, 10_000, "5–10ms"),
        (10_000, 25_000, "10–25ms"),
        (25_000, 50_000, "25–50ms"),
        (50_000, 100_000, "50–100ms"),
        (100_000, 500_000, "100–500ms"),
        (500_000, 1_000_000, "0.5–1s"),
        (1_000_000, 5_000_000, "1–5s"),
        (5_000_000, 30_000_000, "5–30s"),
        (30_000_000, MAX_HIST_US, ">30s"),
    ];
    let total = hist.len();
    if total == 0 {
        return Vec::new();
    }
    let mut counts = [0u64; 16];
    for val in hist.iter_recorded() {
        let v = val.value_iterated_to();
        let c = val.count_at_value();
        let idx = EDGES
            .iter()
            .position(|&(lo, hi, _)| v >= lo && v < hi)
            .unwrap_or(EDGES.len() - 1);
        counts[idx] = counts[idx].saturating_add(c);
    }
    let mut first = 0;
    while first < counts.len() && counts[first] == 0 {
        first += 1;
    }
    let mut last = counts.len();
    while last > first && counts[last - 1] == 0 {
        last -= 1;
    }
    #[allow(clippy::cast_precision_loss)]
    let total_f = total as f64;
    (first..last)
        .map(|i| {
            let (lower_us, upper_us, label) = EDGES[i];
            let count = counts[i];
            #[allow(clippy::cast_precision_loss)]
            let pct = (count as f64 / total_f) * 100.0;
            HistogramBucket {
                label: label.to_owned(),
                lower_us,
                upper_us,
                count,
                pct,
            }
        })
        .collect()
}

/// Builds Gil Tene `1 / (1 - p)` tail-latency curve points comparing Service vs. Corrected latency.
pub fn build_tail_curve(service: &Histogram<u64>, corrected: &Histogram<u64>) -> Vec<TailPoint> {
    const POINTS: &[(f64, &str)] = &[
        (0.50, "p50"),
        (0.75, "p75"),
        (0.90, "p90"),
        (0.95, "p95"),
        (0.98, "p98"),
        (0.99, "p99"),
        (0.995, "p99.5"),
        (0.999, "p99.9"),
        (0.9995, "p99.95"),
        (0.9999, "p99.99"),
        (1.0, "max"),
    ];
    if service.is_empty() && corrected.is_empty() {
        return Vec::new();
    }
    POINTS
        .iter()
        .map(|&(p, label)| TailPoint {
            percentile: p * 100.0,
            label: label.to_owned(),
            service_us: if p >= 1.0 {
                service.max()
            } else {
                service.value_at_quantile(p)
            },
            corrected_us: if p >= 1.0 {
                corrected.max()
            } else {
                corrected.value_at_quantile(p)
            },
        })
        .collect()
}

/// Analyzes run telemetry to emit actionable trading-system benchmark warnings.
pub fn detect_warnings(
    config: &LoadConfig,
    funnel: &OrderFunnel,
    ack_service: &Quantiles,
    ack_corrected: &Quantiles,
    sessions: &[SessionStats],
    time_series: &[TimeSeriesPoint],
) -> Vec<BenchmarkWarning> {
    let mut warnings = Vec::new();

    detect_session_warnings(sessions, &mut warnings);
    detect_order_warnings(config, funnel, &mut warnings);
    detect_latency_warnings(ack_service, ack_corrected, time_series, &mut warnings);

    warnings
}

fn detect_session_warnings(sessions: &[SessionStats], warnings: &mut Vec<BenchmarkWarning>) {
    let total_slips: u64 = sessions.iter().map(|s| s.pacing_slips).sum();
    let max_drift: u64 = sessions
        .iter()
        .map(|s| s.max_pacing_drift_us)
        .max()
        .unwrap_or(0);
    if total_slips > 0 && max_drift > 5_000 {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Warning,
            code: "PACING_SLIP".into(),
            title: "Generator pacing slip (Coordinated Omission risk)".into(),
            detail: format!(
                "{total_slips} sends fell behind schedule (max drift {}). Check Open-Loop Corrected latency or raise batch size.",
                fmt_us(max_drift)
            ),
        });
    }

    let bp: u64 = sessions.iter().map(|s| s.backpressure_events).sum();
    let max_stall: u64 = sessions
        .iter()
        .map(|s| s.max_write_stall_us)
        .max()
        .unwrap_or(0);
    if bp > 0 {
        warnings.push(BenchmarkWarning {
            severity: if max_stall > 20_000 {
                WarningSeverity::Critical
            } else {
                WarningSeverity::Warning
            },
            code: "TCP_BACKPRESSURE".into(),
            title: "TCP send buffer backpressure detected".into(),
            detail: format!(
                "Socket returned WouldBlock {bp} times (max write stall {}). Peer/OMS could not drain TCP fast enough.",
                fmt_us(max_stall)
            ),
        });
    }

    let gaps: u64 = sessions.iter().map(|s| s.seq_gaps).sum();
    let drops: u64 = sessions.iter().map(|s| s.disconnects).sum();
    if gaps > 0 || drops > 0 {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Critical,
            code: "SESSION_FAULTS".into(),
            title: "FIX session gaps or disconnects occurred".into(),
            detail: format!(
                "Observed {gaps} sequence gaps/resends and {drops} unexpected disconnects during the run."
            ),
        });
    }

    for s in sessions {
        if let Some(err) = &s.error {
            warnings.push(BenchmarkWarning {
                severity: WarningSeverity::Critical,
                code: "SESSION_ERROR".into(),
                title: format!("Session '{}' reported an error", s.name),
                detail: err.clone(),
            });
        }
    }
}

fn detect_order_warnings(
    config: &LoadConfig,
    funnel: &OrderFunnel,
    warnings: &mut Vec<BenchmarkWarning>,
) {
    if funnel.unacked_or_orphan > 0 {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Critical,
            code: "ORPHAN_ORDERS".into(),
            title: "Unreconciled / orphan orders after drain".into(),
            detail: format!(
                "{} of {} orders remained open after the {:.1}s drain window.",
                funnel.unacked_or_orphan, funnel.orders_sent, config.drain_timeout_secs
            ),
        });
    }
    if funnel.rejected > 0 && config.broker.reject_pct == 0 {
        #[allow(clippy::cast_precision_loss)]
        let pct = (funnel.rejected as f64 / funnel.orders_sent.max(1) as f64) * 100.0;
        warnings.push(BenchmarkWarning {
            severity: if pct >= 1.0 {
                WarningSeverity::Critical
            } else {
                WarningSeverity::Warning
            },
            code: "UNEXPECTED_REJECTS".into(),
            title: "Unexpected order rejections observed".into(),
            detail: format!(
                "{} orders rejected ({pct:.2}%). Inspect reject reasons breakdown below.",
                funnel.rejected
            ),
        });
    }
}

fn detect_latency_warnings(
    ack_service: &Quantiles,
    ack_corrected: &Quantiles,
    time_series: &[TimeSeriesPoint],
    warnings: &mut Vec<BenchmarkWarning>,
) {
    if ack_service.count > 100 && ack_service.p50_us > 0 {
        let tail_ratio = ack_service.p99_9_us / ack_service.p50_us.max(1);
        if tail_ratio >= 10 && ack_service.p99_9_us >= 5_000 {
            let worst_sec = time_series
                .iter()
                .max_by_key(|p| p.p99_9_us)
                .map_or(0, |p| p.second);
            warnings.push(BenchmarkWarning {
                severity: WarningSeverity::Warning,
                code: "TAIL_SPIKE".into(),
                title: "Severe tail-latency / GC pause spike".into(),
                detail: format!(
                    "p99.9 ({}) is {tail_ratio}x median p50 ({}), peaking around t+{worst_sec}s. Typical of GC pauses, lock contention, or CPU scheduling jitter.",
                    fmt_us(ack_service.p99_9_us),
                    fmt_us(ack_service.p50_us)
                ),
            });
        }
    }
    if ack_corrected.count > 100
        && ack_service.p99_us > 0
        && ack_corrected.p99_us > ack_service.p99_us.saturating_mul(2)
        && ack_corrected.p99_us - ack_service.p99_us >= 2_000
    {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Info,
            code: "QUEUE_DILATION".into(),
            title: "Open-loop queuing dilation detected".into(),
            detail: format!(
                "Open-loop corrected p99 ({}) exceeds service p99 ({}), indicating queuing backlog at peak load.",
                fmt_us(ack_corrected.p99_us),
                fmt_us(ack_service.p99_us)
            ),
        });
    }
}

pub const PASSED: &str = "Passed";
pub const COMPLETED_WITH_WARNINGS: &str = "Completed with Warnings";
pub const SLA_FAILED: &str = "SLA Failed";
pub const FAILED: &str = "Failed";
pub const ABORTED: &str = "Aborted";

/// The one rule for a run status. An abort comes first because the run did not finish, then a
/// session or correlation error, then the SLA checks, then the warnings.
#[allow(clippy::fn_params_excessive_bools)]
pub fn run_status(aborted: bool, failed: bool, sla_passed: bool, warned: bool) -> &'static str {
    if aborted {
        ABORTED
    } else if failed {
        FAILED
    } else if !sla_passed {
        SLA_FAILED
    } else if warned {
        COMPLETED_WITH_WARNINGS
    } else {
        PASSED
    }
}

impl BenchmarkReport {
    /// True when the run finished, no session failed, and every SLA check passed. The headless
    /// runner exits 0 only then.
    pub fn succeeded(&self) -> bool {
        self.status == PASSED || self.status == COMPLETED_WITH_WARNINGS
    }
}

fn latency_checks(
    sla: &SlaTargets,
    sends: bool,
    ack_service: &Quantiles,
    dma: Option<&super::DmaReport>,
) -> Vec<SlaCheck> {
    let mut checks = Vec::new();
    if let Some(dma) = dma {
        for (name, limit, q) in [
            ("Order forward", sla.dma_forward_p99_us, &dma.order_forward),
            ("Ack return", sla.dma_ack_p99_us, &dma.ack_return),
            ("All fill returns", sla.dma_fill_p99_us, &dma.fill_return),
            (
                "Forward + Ack return",
                sla.dma_combined_p99_us,
                &dma.combined_ack,
            ),
        ] {
            if let Some(limit) = limit {
                checks.push(SlaCheck {
                    name: format!("DMA p99 · {name}"),
                    target: format!("<= {}", fmt_us(limit)),
                    actual: if q.count == 0 {
                        "No samples".into()
                    } else {
                        format!("{} (n={})", fmt_us(q.p99_us), q.count)
                    },
                    passed: q.count > 0 && q.p99_us <= limit,
                });
            }
        }
    }
    // A set limit with no samples fails: all orders in warmup, or no Acks, prove nothing.
    if let Some(limit) = sla.max_p99_ack_us
        && sends
    {
        checks.push(SlaCheck {
            name: "End-to-end p99 Ack Latency".into(),
            target: format!("<= {}", fmt_us(limit)),
            actual: if ack_service.count == 0 {
                "No samples".into()
            } else {
                fmt_us(ack_service.p99_us)
            },
            passed: ack_service.count > 0 && ack_service.p99_us <= limit,
        });
    }
    checks
}

/// Measured results that the SLA targets are checked against.
#[derive(Debug)]
pub struct SlaInputs<'a> {
    pub target_rate: Option<f64>,
    pub sustained_rate: f64,
    pub funnel: &'a OrderFunnel,
    pub ack_service: &'a Quantiles,
    pub dma: Option<&'a super::DmaReport>,
    /// Ladder steps after [`super::capacity::evaluate`] set their verdicts.
    pub steps: &'a [StepSummary],
}

/// Evaluates user-defined SLA targets against measured results. The configuration alone decides
/// which limits apply: a limit on the orders that FIXTester sends needs an initiator, Min Rate
/// needs a target rate, and a DMA limit needs DMA timing. A limit that applies always gets a row,
/// and a row with no data to check fails.
pub fn evaluate_sla(config: &LoadConfig, measured: &SlaInputs<'_>) -> (bool, Vec<SlaCheck>) {
    let sla = &config.sla;
    let sends = !config.initiator_profile_ids.is_empty();
    let funnel = measured.funnel;
    let mut checks = latency_checks(sla, sends, measured.ack_service, measured.dma);
    if let Some(max_rej) = sla.max_reject_pct
        && sends
    {
        #[allow(clippy::cast_precision_loss)]
        let actual_pct = (funnel.orders_sent > 0)
            .then(|| (funnel.rejected as f64 / funnel.orders_sent as f64) * 100.0);
        checks.push(SlaCheck {
            name: "Reject Rate".into(),
            target: format!("<= {max_rej:.2}%"),
            actual: actual_pct.map_or_else(|| "No orders sent".into(), |p| format!("{p:.2}%")),
            passed: actual_pct.is_some_and(|p| p <= max_rej),
        });
    }
    if let Some(max_unacked) = sla.max_unacked {
        checks.push(SlaCheck {
            name: "Open orders after drain".into(),
            target: format!("<= {max_unacked}"),
            actual: funnel.unacked_or_orphan.to_string(),
            passed: funnel.unacked_or_orphan <= max_unacked,
        });
    }
    if let (Some(min_pct), Some(tgt)) = (sla.min_sustained_rate_pct, measured.target_rate)
        && tgt > 0.0
    {
        let sustained_rate = measured.sustained_rate;
        let achieved_pct = (sustained_rate / tgt) * 100.0;
        checks.push(SlaCheck {
            name: "Sustained Rate vs Target".into(),
            target: format!(">= {min_pct:.1}%"),
            actual: format!("{achieved_pct:.1}% ({sustained_rate:.0}/s)"),
            passed: achieved_pct >= min_pct,
        });
    }
    if sends
        && matches!(config.schedule, ScheduleKind::StepLadder { .. })
        && super::capacity::judges_steps(config)
    {
        checks.push(ladder_check(measured.steps));
    }
    let all_passed = checks.iter().all(|c| c.passed);
    (all_passed, checks)
}

/// One row for the whole ladder: it passes only when every step ran and passed.
fn ladder_check(steps: &[StepSummary]) -> SlaCheck {
    use super::capacity::StepVerdict;
    let first_bad = steps.iter().find(|s| s.verdict != Some(StepVerdict::Pass));
    SlaCheck {
        name: "Every Capacity Ladder step".into(),
        target: "PASS".into(),
        actual: match first_bad {
            _ if steps.is_empty() => "No steps measured".into(),
            None => format!("{} of {} PASS", steps.len(), steps.len()),
            Some(s) => format!(
                "Step {} {}: {}",
                s.step_index,
                s.verdict.map_or("has no verdict", StepVerdict::label),
                s.failures.join("; ")
            ),
        },
        passed: !steps.is_empty() && first_bad.is_none(),
    }
}

pub fn fmt_us(us: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    if us >= 1_000_000 {
        format!("{:.2} s", us as f64 / 1_000_000.0)
    } else if us >= 1_000 {
        format!("{:.2} ms", us as f64 / 1_000.0)
    } else {
        format!("{us} µs")
    }
}

pub fn fmt_secs(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0.00 s".into();
    }
    if secs < 0.001 {
        format!("{:.0} µs", secs * 1_000_000.0)
    } else if secs < 1.0 {
        format!("{:.2} ms", secs * 1_000.0)
    } else if secs < 60.0 {
        format!("{secs:.2} s")
    } else {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let total_tenths = (secs * 10.0).round() as u64;
        let mins = total_tenths / 600;
        #[allow(clippy::cast_precision_loss)]
        let rem_secs = (total_tenths % 600) as f64 / 10.0;
        format!("{mins}m {rem_secs:.1}s")
    }
}

/// Formats a completion-time delta (`curr` vs `base`), returning `(label, improved)`.
/// Lower time is better (`improved == true` when `curr <= base`).
pub fn fmt_time_delta(curr: f64, base: f64) -> Option<(String, bool)> {
    if !curr.is_finite() || !base.is_finite() || base <= 0.0 {
        return None;
    }
    let diff = curr - base;
    let pct = (diff / base) * 100.0;
    let improved = diff <= 0.0;
    let sign = if diff >= 0.0 { "+" } else { "-" };
    let abs_diff = fmt_secs(diff.abs());
    let speedup = if curr > 0.0 {
        let ratio = base / curr;
        if ratio >= 1.05 {
            format!(" · {ratio:.2}× faster")
        } else if ratio <= 0.95 {
            format!(" · {:.2}× slower", curr / base)
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    Some((format!("{sign}{abs_diff} ({pct:+.1}%{speedup})"), improved))
}
