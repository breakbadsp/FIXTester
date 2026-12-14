//! High-throughput FIX Load Generator, Fast-Broker Simulator, and Benchmarking Coordinator.

mod advanced;
pub mod broker;
pub mod config;
mod dma;
mod dma_chart;
pub mod initiator;
mod measurements;
pub mod metrics;
pub mod report;
pub mod wire;

use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fix_session::Role;
use serde::Serialize;

use crate::model::now;
use crate::store::{SavedProfile, Store};
use crate::{Result, invalid};

pub use config::{
    BatchingConfig, BrokerCancelPolicy, BrokerReplacePolicy, CaptureMode, FastBrokerConfig,
    InjectionMode, LifecycleTrigger, LoadConfig, LoadPreset, OrderMixConfig, PartialSplit,
    ScheduleKind, SideMix, SlaTargets, builtin_load_presets,
};
pub use dma::{DmaDiagnostics, DmaReport};
pub use dma_chart::{DMA_COLORS, DmaChart, DmaPlot, DmaPoint};
pub use metrics::{
    BenchmarkReport, BenchmarkWarning, HistogramBucket, OrderFunnel, Quantiles, SessionStats,
    SlaCheck, StepSummary, TailPoint, TimeSeriesPoint, WarningSeverity, fmt_us,
};

use broker::{BrokerOutcome, run_broker_worker};
use initiator::{InitiatorOutcome, LiveCounters, run_initiator_worker};
use metrics::{
    WorkerHistograms, build_log_buckets, build_tail_curve, detect_warnings, evaluate_sla,
    extract_quantiles,
};

#[derive(Debug, Clone, Serialize)]
pub struct LoadStatus {
    pub active_profile_ids: Vec<i64>,
    pub running: bool,
    pub phase: String,
    pub elapsed_secs: f64,
    pub planned_orders: u64,
    pub orders_sent: u64,
    pub warmup_orders: u64,
    pub acked: u64,
    pub partial_fills: u64,
    pub full_fills: u64,
    pub replaces_sent: u64,
    pub cancels_sent: u64,
    pub rejected: u64,
    pub inflight: u64,
    pub broker_received: u64,
    pub broker_sent: u64,
    pub current_rate: f64,
    pub latest_p50_us: u64,
    pub latest_p99_us: u64,
    pub latest_p99_9_us: u64,
    pub latest_report: Option<BenchmarkReport>,
    pub last_error: Option<String>,
}

impl Default for LoadStatus {
    fn default() -> Self {
        Self {
            active_profile_ids: Vec::new(),
            running: false,
            phase: "Idle".into(),
            elapsed_secs: 0.0,
            planned_orders: 0,
            orders_sent: 0,
            warmup_orders: 0,
            acked: 0,
            partial_fills: 0,
            full_fills: 0,
            replaces_sent: 0,
            cancels_sent: 0,
            rejected: 0,
            inflight: 0,
            broker_received: 0,
            broker_sent: 0,
            current_rate: 0.0,
            latest_p50_us: 0,
            latest_p99_us: 0,
            latest_p99_9_us: 0,
            latest_report: None,
            last_error: None,
        }
    }
}

#[derive(Debug)]
struct ActiveRun {
    started: Instant,
    planned_orders: u64,
    warmup_secs: f64,
    active_profile_ids: Vec<i64>,
    live: Arc<LiveCounters>,
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct SharedResult {
    latest_report: Option<BenchmarkReport>,
    last_error: Option<String>,
}

/// Manages the lifecycle of a coordinated multi-session load/benchmark run.
#[derive(Debug, Default)]
pub struct LoadCoordinator {
    active: Option<ActiveRun>,
    result: Arc<Mutex<SharedResult>>,
}

impl LoadCoordinator {
    pub fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.done.load(Ordering::Acquire))
    }

    pub fn uses_profile(&self, id: i64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.done.load(Ordering::Acquire) && a.active_profile_ids.contains(&id))
    }

    pub fn fingerprint(&self) -> u64 {
        let Some(active) = &self.active else {
            return 0;
        };
        let done = u64::from(active.done.load(Ordering::Acquire));
        let sent = active.live.orders_sent.load(Ordering::Relaxed);
        let acked = active.live.acked.load(Ordering::Relaxed);
        let fills = active.live.full_fills.load(Ordering::Relaxed);
        let brk = active.live.broker_sent.load(Ordering::Relaxed);
        done.wrapping_mul(131)
            .wrapping_add(sent.wrapping_mul(31))
            .wrapping_add(acked.wrapping_mul(17))
            .wrapping_add(fills.wrapping_mul(7))
            .wrapping_add(brk)
    }

    #[allow(clippy::too_many_lines)]
    pub fn start(&mut self, store: &Store, config: LoadConfig) -> Result<()> {
        for &id in config
            .initiator_profile_ids
            .iter()
            .chain(&config.acceptor_profile_ids)
        {
            store.lab.available(id)?;
        }
        if self.is_running() {
            return Err(invalid("A load test is already running. Stop it first."));
        }
        config.validate()?;

        let all_profiles = store.profiles()?;
        let initiators = collect_profiles(
            &all_profiles,
            &config.initiator_profile_ids,
            Role::Initiator,
        )?;
        let acceptors =
            collect_profiles(&all_profiles, &config.acceptor_profile_ids, Role::Acceptor)?;

        let mut init_pairs = Vec::with_capacity(initiators.len());
        for p in initiators {
            let cp = store.checkpoint(p.id)?;
            init_pairs.push((p, cp.seq));
        }
        let mut acc_pairs = Vec::with_capacity(acceptors.len());
        for p in acceptors {
            let cp = store.checkpoint(p.id)?;
            acc_pairs.push((p, cp.seq));
        }

        let mut active_profile_ids = Vec::with_capacity(init_pairs.len() + acc_pairs.len());
        active_profile_ids.extend(init_pairs.iter().map(|(p, _)| p.id));
        active_profile_ids.extend(acc_pairs.iter().map(|(p, _)| p.id));

        let planned_orders = config
            .schedule
            .planned_orders_per_initiator()
            .saturating_mul(init_pairs.len() as u64);
        let warmup_secs = config.warmup_secs;
        let live = Arc::new(LiveCounters {
            dma: if config.dma {
                Some(Mutex::new(dma::DmaTracker::new(dma::DMA_CAPACITY)?))
            } else {
                None
            },
            ..LiveCounters::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let abort = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let connector = store.connector();
        let result_slot = Arc::clone(&self.result);
        {
            let mut res = result_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            res.last_error = None;
            res.latest_report = None;
        }

        let started_ms = now().0;
        let run_serial = store.next_serial()?;
        let run = RunIdentity::new(started_ms, run_serial);
        let live_c = Arc::clone(&live);
        let stop_c = Arc::clone(&stop);
        let abort_c = Arc::clone(&abort);
        let done_c = Arc::clone(&done);

        let handle = thread::Builder::new()
            .name("fix-load-coord".into())
            .spawn(move || {
                crate::log_event(format_args!(
                    "Load test starting ({} initiators, {} acceptors)",
                    init_pairs.len(),
                    acc_pairs.len()
                ));
                let outcome = execute_coordinated_run(
                    connector, &run, &config, init_pairs, acc_pairs, &live_c, &stop_c, &abort_c,
                );
                let mut res = result_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match outcome {
                    Ok(report) => {
                        let state = if abort_c.load(Ordering::Relaxed) {
                            "aborted"
                        } else {
                            "finished"
                        };
                        crate::log_event(format_args!("Load test {state}"));
                        res.latest_report = Some(report);
                        res.last_error = None;
                    }
                    Err(err) => {
                        crate::log_event(format_args!("Load test failed: {err}"));
                        res.last_error = Some(err.to_string());
                    }
                }
                done_c.store(true, Ordering::Release);
            })?;

        self.active = Some(ActiveRun {
            started: Instant::now(),
            planned_orders,
            warmup_secs,
            active_profile_ids,
            live,
            stop,
            abort,
            done,
            handle: Some(handle),
        });
        Ok(())
    }

    pub fn stop(&self, abort: bool) {
        if let Some(active) = &self.active {
            active.stop.store(true, Ordering::Relaxed);
            if abort {
                active.abort.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn status(&mut self) -> LoadStatus {
        if let Some(active) = &mut self.active
            && active.done.load(Ordering::Acquire)
            && let Some(h) = active.handle.take()
        {
            let _ = h.join();
        }
        let shared = self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_values();

        let Some(active) = &self.active else {
            return LoadStatus {
                latest_report: shared.0,
                last_error: shared.1,
                ..LoadStatus::default()
            };
        };

        let running = !active.done.load(Ordering::Acquire);
        let elapsed = active.started.elapsed().as_secs_f64();
        let orders_sent = active.live.orders_sent.load(Ordering::Relaxed);
        let phase = if !running {
            "Complete".into()
        } else if active.stop.load(Ordering::Relaxed) {
            "Draining".into()
        } else if elapsed < active.warmup_secs {
            "Warmup".into()
        } else {
            "Running".into()
        };
        #[allow(clippy::cast_precision_loss)]
        let current_rate = if elapsed > 0.05 {
            orders_sent as f64 / elapsed
        } else {
            0.0
        };

        LoadStatus {
            active_profile_ids: if running {
                active.active_profile_ids.clone()
            } else {
                Vec::new()
            },
            running,
            phase,
            elapsed_secs: elapsed,
            planned_orders: active.planned_orders,
            orders_sent,
            warmup_orders: active.live.warmup_orders.load(Ordering::Relaxed),
            acked: active.live.acked.load(Ordering::Relaxed),
            partial_fills: active.live.partial_fills.load(Ordering::Relaxed),
            full_fills: active.live.full_fills.load(Ordering::Relaxed),
            replaces_sent: active.live.replaces_sent.load(Ordering::Relaxed),
            cancels_sent: active.live.cancels_sent.load(Ordering::Relaxed),
            rejected: active.live.rejected.load(Ordering::Relaxed),
            inflight: active.live.inflight.load(Ordering::Relaxed),
            broker_received: active.live.broker_received.load(Ordering::Relaxed),
            broker_sent: active.live.broker_sent.load(Ordering::Relaxed),
            current_rate,
            latest_p50_us: active.live.latest_p50_us.load(Ordering::Relaxed),
            latest_p99_us: active.live.latest_p99_us.load(Ordering::Relaxed),
            latest_p99_9_us: active.live.latest_p99_9_us.load(Ordering::Relaxed),
            latest_report: shared.0,
            last_error: shared.1,
        }
    }

    pub fn shutdown(&mut self) {
        self.stop(true);
        if let Some(active) = &mut self.active
            && let Some(h) = active.handle.take()
        {
            let _ = h.join();
        }
    }
}

impl SharedResult {
    fn clone_values(&self) -> (Option<BenchmarkReport>, Option<String>) {
        (self.latest_report.clone(), self.last_error.clone())
    }
}

impl Drop for LoadCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn collect_profiles(
    all: &[SavedProfile],
    ids: &[i64],
    expected_role: Role,
) -> Result<Vec<SavedProfile>> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let saved = all
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or_else(|| invalid(format!("Selected profile {id} was not found.")))?;
        if saved.profile.role != expected_role {
            return Err(invalid(format!(
                "Profile '{}' has the wrong role for this slot.",
                saved.profile.name
            )));
        }
        if !out.iter().any(|p: &SavedProfile| p.id == id) {
            out.push(saved);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct RunIdentity {
    started_ms: u64,
    serial: u64,
    tag: String,
}

impl RunIdentity {
    fn new(started_ms: u64, serial: u64) -> Self {
        Self {
            started_ms,
            serial,
            tag: make_run_tag(started_ms, serial),
        }
    }

    fn report_id(&self) -> String {
        format!("run-{:013}-{}", self.started_ms, self.serial)
    }
}

fn encode_base36(mut value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    if value == 0 {
        return String::from("0");
    }
    let mut chars = [0u8; 13];
    let mut idx = chars.len();
    while value > 0 {
        idx -= 1;
        let digit = usize::try_from(value % 36).unwrap_or(0);
        chars[idx] = DIGITS[digit];
        value /= 36;
    }
    chars[idx..].iter().map(|&b| char::from(b)).collect()
}

fn make_run_tag(started_ms: u64, run_serial: u64) -> String {
    format!(
        "{}-{}",
        encode_base36(started_ms),
        encode_base36(run_serial)
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn execute_coordinated_run(
    open_store: impl FnOnce() -> Result<Store>,
    run: &RunIdentity,
    config: &LoadConfig,
    init_pairs: Vec<(SavedProfile, fix_session::SequenceNumbers)>,
    acc_pairs: Vec<(SavedProfile, fix_session::SequenceNumbers)>,
    live: &Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<BenchmarkReport> {
    let wall_start = Instant::now();
    let broker_stop = Arc::new(AtomicBool::new(false));

    // 1. Spawn all Fast Broker acceptors first and wait until listening.
    let mut broker_handles = Vec::with_capacity(acc_pairs.len());
    let mut broker_ready = Vec::with_capacity(acc_pairs.len());
    for (saved, seq) in acc_pairs {
        let (ready, receiver) = std::sync::mpsc::channel();
        broker_ready.push(receiver);
        let run_tag = run.tag.clone();
        let b_cfg = config.broker.clone();
        let batch = config.batching.clone();
        let live_c = Arc::clone(live);
        let b_stop = if init_pairs.is_empty() {
            Arc::clone(stop)
        } else {
            Arc::clone(&broker_stop)
        };
        let b_abort = Arc::clone(abort);
        let h = thread::Builder::new()
            .name(format!("fix-broker-{}", saved.id))
            .spawn(move || {
                run_broker_worker(
                    &saved, seq, &run_tag, b_cfg, &batch, live_c, &ready, &b_stop, &b_abort,
                )
            })?;
        broker_handles.push(h);
    }

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    let listeners: Vec<_> = broker_ready
        .into_iter()
        .filter_map(|receiver| {
            receiver
                .recv_timeout(ready_deadline.saturating_duration_since(Instant::now()))
                .ok()
        })
        .collect();

    // 2. Spawn all Initiator load workers.
    let mut init_handles = Vec::with_capacity(init_pairs.len());
    for (saved, seq) in init_pairs {
        let run_tag = run.tag.clone();
        let cfg_c = config.clone();
        let live_c = Arc::clone(live);
        let stop_c = Arc::clone(stop);
        let abort_c = Arc::clone(abort);
        let h = thread::Builder::new()
            .name(format!("fix-load-{}", saved.id))
            .spawn(move || {
                run_initiator_worker(saved, seq, &run_tag, cfg_c, live_c, &stop_c, &abort_c)
            })?;
        init_handles.push(h);
    }

    let mut init_outcomes = Vec::with_capacity(init_handles.len());
    for h in init_handles {
        if let Ok(outcome) = h.join() {
            init_outcomes.push(outcome);
        }
    }

    // Signal brokers to drain and exit once initiators finish.
    broker_stop.store(true, Ordering::Relaxed);
    for listener in listeners {
        let _ = listener.wake();
    }
    let mut broker_outcomes = Vec::with_capacity(broker_handles.len());
    for h in broker_handles {
        if let Ok(outcome) = h.join() {
            broker_outcomes.push(outcome);
        }
    }

    let duration_secs = wall_start.elapsed().as_secs_f64().max(0.001);
    let mut dma_us = None;
    let timing = live.dma.as_ref().map(|dma| {
        let tracker = dma
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut timing = tracker.report();
        if let Some(init) = init_outcomes.first() {
            timing.open_acked = init.open_acked;
            timing.awaiting_ack = init.stats.unacked.saturating_sub(init.open_acked);
            timing.injection_secs = init.injection_secs;
        }
        dma_us = Some(tracker.measurements());
        timing
    });
    let mut report = assemble_report(
        run,
        duration_secs,
        config,
        &init_outcomes,
        &broker_outcomes,
        timing,
    )?;
    if let Some(timing) = &report.dma
        && timing.diagnostics.has_errors()
    {
        report.warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Critical,
            code: "dma_correlation".into(),
            title: "DMA correlation is incomplete".into(),
            detail: format!(
                "{} Only matched events contribute to DMA latency.",
                timing.diagnostics.summary()
            ),
        });
        report.status = "Failed".into();
    }

    // Checkpoint final sequence numbers & persist benchmark report in SQLite.
    let store = open_store()?;
    for o in &init_outcomes {
        let _ = store.set_sequences(
            o.stats.profile_id,
            o.final_seq.next_sender,
            o.final_seq.next_target,
        );
    }
    for o in &broker_outcomes {
        let _ = store.set_sequences(
            o.stats.profile_id,
            o.final_seq.next_sender,
            o.final_seq.next_target,
        );
    }
    let measurements = measurements::Measurements {
        version: measurements::VERSION,
        run_id: report.id.clone(),
        initiators: init_outcomes.into_iter().map(Into::into).collect(),
        dma_us,
    };
    report::save_report(&store, &report, &measurements)?;

    Ok(report)
}

#[allow(clippy::too_many_lines)]
fn assemble_report(
    run: &RunIdentity,
    duration_secs: f64,
    config: &LoadConfig,
    inits: &[InitiatorOutcome],
    brokers: &[BrokerOutcome],
    dma: Option<DmaReport>,
) -> Result<BenchmarkReport> {
    let mut merged = WorkerHistograms::new()?;
    let mut funnel = OrderFunnel::default();
    let mut sessions = Vec::with_capacity(inits.len() + brokers.len());
    let mut reject_reasons: BTreeMap<String, u64> = BTreeMap::new();
    let mut series_map: BTreeMap<u64, TimeSeriesPoint> = BTreeMap::new();
    let mut step_summaries: Vec<StepSummary> = Vec::new();
    let mut steady_secs = 0.0f64;

    for o in inits {
        if let Some(ref h) = o.histograms {
            merged.merge_from(h);
        }
        funnel.orders_sent += o.stats.orders_sent;
        funnel.warmup_orders += o.warmup_orders;
        funnel.acked += o.stats.acks;
        funnel.replaces_sent += o.stats.replaces;
        funnel.replaces_acked += o.replaces_acked;
        funnel.cancels_sent += o.stats.cancels;
        funnel.cancels_acked += o.cancels_acked;
        funnel.partial_fills += o.stats.partial_fills;
        funnel.full_fills += o.stats.full_fills;
        funnel.rejected += o.stats.rejects;
        funnel.unacked_or_orphan += o.stats.unacked;
        steady_secs = steady_secs.max(o.steady_secs);
        sessions.push(o.stats.clone());
        for (reason, cnt) in &o.reject_reasons {
            *reject_reasons.entry(reason.clone()).or_insert(0) += cnt;
        }
        for pt in &o.time_series {
            let entry = series_map
                .entry(pt.second)
                .or_insert_with(|| TimeSeriesPoint {
                    second: pt.second,
                    ..TimeSeriesPoint::default()
                });
            entry.tx_orders += pt.tx_orders;
            entry.tx_replaces += pt.tx_replaces;
            entry.tx_cancels += pt.tx_cancels;
            entry.rx_acks += pt.rx_acks;
            entry.timed_acks += pt.timed_acks;
            entry.rx_fills += pt.rx_fills;
            entry.rx_rejects += pt.rx_rejects;
            entry.inflight += pt.inflight;
            entry.p50_us = entry.p50_us.max(pt.p50_us);
            entry.p99_us = entry.p99_us.max(pt.p99_us);
            entry.p99_9_us = entry.p99_9_us.max(pt.p99_9_us);
            entry.target_rate += pt.target_rate;
        }
        if !o.step_summaries.is_empty() {
            if step_summaries.is_empty() {
                step_summaries.clone_from(&o.step_summaries);
            } else {
                for s in &o.step_summaries {
                    if let Some(acc) = step_summaries
                        .iter_mut()
                        .find(|x| x.step_index == s.step_index)
                    {
                        acc.target_rate = acc.target_rate.saturating_add(s.target_rate);
                        acc.achieved_rate += s.achieved_rate;
                        acc.orders_sent = acc.orders_sent.saturating_add(s.orders_sent);
                        acc.p50_us = acc.p50_us.max(s.p50_us);
                        acc.p99_us = acc.p99_us.max(s.p99_us);
                        acc.p99_9_us = acc.p99_9_us.max(s.p99_9_us);
                        acc.rejects = acc.rejects.saturating_add(s.rejects);
                    } else {
                        step_summaries.push(s.clone());
                    }
                }
            }
        }
    }
    for b in brokers {
        sessions.push(b.stats.clone());
    }

    let time_series: Vec<TimeSeriesPoint> = series_map.into_values().collect();
    let peak_orders_per_sec = time_series.iter().map(|p| p.tx_orders).max().unwrap_or(0);
    let rate_secs = if config.dma {
        inits
            .first()
            .map_or(duration_secs, |o| o.injection_secs.max(0.000_001))
    } else {
        duration_secs
    };
    #[allow(clippy::cast_precision_loss)]
    let sustained_orders_per_sec = funnel.orders_sent as f64 / rate_secs;
    let sent_msgs: u64 = sessions.iter().map(|s| s.tx_msgs).sum();
    let recv_msgs: u64 = sessions.iter().map(|s| s.rx_msgs).sum();

    let ack_service = extract_quantiles(&merged.ack_service);
    let ack_corrected = extract_quantiles(&merged.ack_corrected);
    let first_fill = extract_quantiles(&merged.first_fill);
    let full_fill = extract_quantiles(&merged.full_fill);
    let replace_ack = extract_quantiles(&merged.replace_ack);
    let cancel_ack = extract_quantiles(&merged.cancel_ack);
    let ack_histogram = build_log_buckets(&merged.ack_service);
    let tail_curve = build_tail_curve(&merged.ack_service, &merged.ack_corrected);

    let target_rate = planned_target_rate(config, inits.len());
    let (sla_passed, sla_checks) = evaluate_sla(
        &config.sla,
        target_rate,
        sustained_orders_per_sec,
        &funnel,
        &ack_service,
        dma.as_ref(),
    );
    let warnings = detect_warnings(
        config,
        &funnel,
        &ack_service,
        &ack_corrected,
        &sessions,
        &time_series,
    );
    let status = if sessions.iter().any(|s| s.error.is_some()) {
        "Failed".into()
    } else if !sla_passed {
        "SLA Failed".into()
    } else if !warnings.is_empty() {
        "Completed with Warnings".into()
    } else {
        "Passed".into()
    };

    Ok(BenchmarkReport {
        measurement_version: Some(measurements::VERSION),
        id: run.report_id(),
        name: if config.name.trim().is_empty() {
            "Load Benchmark".into()
        } else {
            config.name.clone()
        },
        started_ms: run.started_ms,
        duration_secs,
        steady_secs: if steady_secs > 0.0 {
            steady_secs
        } else {
            duration_secs
        },
        status,
        sla_passed,
        sla_checks,
        config: config.clone(),
        sustained_orders_per_sec,
        peak_orders_per_sec,
        total_tx_msgs: sent_msgs,
        total_rx_msgs: recv_msgs,
        funnel,
        ack_service,
        ack_corrected,
        first_fill,
        full_fill,
        replace_ack,
        cancel_ack,
        ack_histogram,
        tail_curve,
        time_series,
        capacity_ladder: step_summaries,
        sessions,
        reject_reasons,
        warnings,
        dma,
    })
}

#[allow(clippy::cast_precision_loss)]
fn planned_target_rate(config: &LoadConfig, num_inits: usize) -> Option<f64> {
    if num_inits == 0 {
        return None;
    }
    let per_init = match config.schedule {
        ScheduleKind::CountInDuration {
            count,
            duration_secs,
        } if duration_secs > 0.0 => Some(count as f64 / duration_secs),
        ScheduleKind::TargetRate { rate_per_sec, .. } => Some(rate_per_sec as f64),
        ScheduleKind::CountInDuration { .. }
        | ScheduleKind::StepLadder { .. }
        | ScheduleKind::MaxBurst { .. } => None,
    };
    per_init.map(|r| r * num_inits as f64)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::Profile;
    use fix_dict::Version;
    use std::net::TcpListener;

    #[test]
    fn legacy_run_keeps_standard_exports_without_inventing_samples() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("legacy.db")).unwrap();
        let mut old = assemble_report(
            &RunIdentity::new(123, 1),
            1.0,
            &LoadConfig::default(),
            &[],
            &[],
            None,
        )
        .unwrap();
        old.measurement_version = None;
        store
            .put_kv(
                "load_report",
                &old.id,
                &serde_json::to_string(&old).unwrap(),
            )
            .unwrap();
        assert_eq!(report::list_reports(&store).unwrap().len(), 1);
        assert!(report::export_report(&store, &old.id, "html").is_ok());
        for format in ["advanced", "raw"] {
            assert!(report::export_report(&store, &old.id, format).is_err());
        }
    }

    #[test]
    fn quick_smoke_completes_without_rejects_and_keeps_seconds_separate() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("smoke.sqlite3")).unwrap();
        let pair = store.create_loopback_pair().unwrap();
        let mut config = builtin_load_presets().remove(0).config;
        config.initiator_profile_ids = vec![pair.initiator_id];
        config.acceptor_profile_ids = vec![pair.acceptor_id];
        let mut coord = LoadCoordinator::default();
        coord.start(&store, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let report = coord.status().latest_report.unwrap();
        assert_eq!(report.funnel.acked, 1000);
        assert_eq!(report.funnel.rejected, 0);
        assert_eq!(report.funnel.unacked_or_orphan, 0);
        assert_eq!(report.time_series[0].second, 0);
        assert_eq!(report.time_series[1].second, 1);
        assert_eq!(
            report.time_series.iter().map(|p| p.tx_orders).sum::<u64>(),
            1000
        );
        assert!(report.peak_orders_per_sec < 1000);
    }

    #[test]
    fn closed_loop_ladder_finishes_at_the_inflight_limit_without_fills() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("ladder.sqlite3")).unwrap();
        let pair = store.create_loopback_pair().unwrap();
        let config = LoadConfig {
            initiator_profile_ids: vec![pair.initiator_id],
            acceptor_profile_ids: vec![pair.acceptor_id],
            schedule: ScheduleKind::StepLadder {
                start_rate: 5,
                end_rate: 10,
                step_rate: 5,
                step_secs: 0.2,
            },
            injection: InjectionMode::ClosedLoop { max_inflight: 1 },
            broker: FastBrokerConfig {
                partial_fills: 0,
                full_fill_remainder: false,
                ..FastBrokerConfig::default()
            },
            warmup_secs: 0.0,
            drain_timeout_secs: 0.1,
            ..LoadConfig::default()
        };
        let mut coord = LoadCoordinator::default();
        coord.start(&store, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "ladder did not finish");
            thread::sleep(Duration::from_millis(10));
        }
        let report = coord.status().latest_report.unwrap();
        assert_eq!(report.funnel.orders_sent, 1);
        assert_eq!(report.funnel.acked, 1);
        assert_eq!(report.funnel.full_fills, 0);
        let (_, _, bytes) = report::export_report(&store, &report.id, "raw").unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let steps = &raw["measurements"]["initiators"][0]["step_ack_us"];
        assert_eq!(steps[0][0][1], 1);
        assert_eq!(steps[1], serde_json::json!([]));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn high_speed_loopback_load_benchmark_produces_hdr_histograms_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("load.sqlite3")).unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();

        let acc = store
            .save_profile(
                None,
                &Profile {
                    name: "FastBroker".into(),
                    version: Version::Fix44,
                    sender: "BROKER".into(),
                    target: "LOAD1".into(),
                    role: Role::Acceptor,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();
        let init = store
            .save_profile(
                None,
                &Profile {
                    name: "LoadGen".into(),
                    version: Version::Fix44,
                    sender: "LOAD1".into(),
                    target: "BROKER".into(),
                    role: Role::Initiator,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();

        let cfg = LoadConfig {
            name: "Loopback 500-order Turbo Test".into(),
            dma: false,
            dma_pending_new: false,
            initiator_profile_ids: vec![init],
            acceptor_profile_ids: vec![acc],
            schedule: ScheduleKind::MaxBurst { count: 500 },
            injection: InjectionMode::OpenLoop,
            warmup_secs: 0.0,
            drain_timeout_secs: 5.0,
            batching: BatchingConfig {
                batch_size: 32,
                busy_poll: false,
                flush_interval_us: 200,
                tcp_nodelay: true,
                socket_buf_kb: 256,
                capture_mode: CaptureMode::Turbo,
            },
            orders: OrderMixConfig {
                symbols: "AAPL,MSFT".into(),
                replace_pct: 10,
                cancel_pct: 5,
                additional_tags: "1=QA_ACCT;58=LOAD".into(),
                ..OrderMixConfig::default()
            },
            broker: FastBrokerConfig {
                auto_ack: true,
                partial_fills: 1,
                full_fill_remainder: true,
                ..FastBrokerConfig::default()
            },
            sla: SlaTargets::default(),
        };

        let mut coord = LoadCoordinator::default();
        coord.start(&store, cfg).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && coord.is_running() {
            thread::sleep(Duration::from_millis(20));
        }
        let st = coord.status();
        assert!(!st.running, "expected load run to complete");
        let rep = st.latest_report.expect("expected BenchmarkReport");
        assert_eq!(rep.funnel.orders_sent, 500);
        assert_eq!(rep.funnel.acked, 500);
        assert_eq!(rep.funnel.unacked_or_orphan, 0);
        assert!(rep.ack_service.count > 0);
        assert!(!rep.ack_histogram.is_empty());
        assert!(!rep.tail_curve.is_empty());

        let html = report::render_html_report(&rep);
        assert!(html.contains(">Samples</text>") && html.contains(">µs</text>"));
        assert!(html.contains("FIXTester Benchmark Report"));
        assert!(html.contains("<svg"));
        let csv = report::render_csv_report(&rep);
        assert!(csv.contains("new_to_ack_service"));

        // Verify persisted in SQLite and sequences checkpointed.
        let saved = report::list_reports(&store).unwrap();
        assert_eq!(saved.len(), 1);
        assert!(store.checkpoint(init).unwrap().seq.next_sender > 500);
    }

    #[test]
    fn validation_blocks_dos_injection_and_rng_overflow() {
        let mut cfg = LoadConfig {
            initiator_profile_ids: vec![1],
            schedule: ScheduleKind::StepLadder {
                start_rate: 1,
                end_rate: 100_000_000,
                step_rate: 1,
                step_secs: 1.0,
            },
            ..LoadConfig::default()
        };
        assert!(cfg.validate().is_err());

        cfg.schedule = ScheduleKind::MaxBurst { count: 10 };
        cfg.injection = InjectionMode::ClosedLoop { max_inflight: 0 };
        assert!(cfg.validate().is_err());

        cfg.injection = InjectionMode::OpenLoop;
        cfg.orders.symbols = "AAPL\x0154=2".into();
        assert!(cfg.validate().is_err());

        cfg.orders.symbols = "AAPL".into();
        cfg.broker.reject_text = "Bad\x0139=2".into();
        assert!(cfg.validate().is_err());

        let mut rng = wire::FastRng::new(42);
        let _ = rng.range_u64(0, u64::MAX);
    }

    #[test]
    fn dma_requires_one_pair_and_new_orders_and_keeps_legacy_json_valid() {
        let mut config = LoadConfig {
            dma: true,
            initiator_profile_ids: vec![1],
            acceptor_profile_ids: vec![2],
            ..LoadConfig::default()
        };
        assert!(config.validate().is_ok());
        config.acceptor_profile_ids.clear();
        assert!(config.validate().is_err());
        config.acceptor_profile_ids = vec![2, 3];
        assert!(config.validate().is_err());
        config.acceptor_profile_ids = vec![2];
        config.orders.replace_pct = 1;
        assert!(config.validate().is_err());
        config.orders.replace_pct = 0;
        config.orders.cancel_pct = 1;
        assert!(config.validate().is_err());
        let mut legacy = serde_json::to_value(config).unwrap();
        legacy.as_object_mut().unwrap().remove("dma");
        let legacy: LoadConfig = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.dma);
        assert!(legacy.validate().is_ok());
    }

    #[test]
    fn dma_sla_checks_each_path_and_fails_missing_samples() {
        let mut dma = DmaReport::default();
        dma.order_forward = Quantiles {
            count: 100,
            p99_us: 10,
            ..Quantiles::default()
        };
        dma.ack_return = dma.order_forward.clone();
        dma.combined_ack = Quantiles {
            count: 100,
            p99_us: 20,
            ..Quantiles::default()
        };
        let sla = SlaTargets {
            max_p99_ack_us: Some(1),
            dma_forward_p99_us: Some(10),
            dma_ack_p99_us: Some(9),
            dma_fill_p99_us: Some(100),
            dma_combined_p99_us: Some(20),
            ..SlaTargets::default()
        };
        let (pass, checks) = evaluate_sla(
            &sla,
            None,
            0.0,
            &OrderFunnel::default(),
            &dma.ack_return,
            Some(&dma),
        );
        assert!(!pass);
        assert_eq!(
            checks.iter().map(|c| c.passed).collect::<Vec<_>>(),
            [true, false, false, true, false]
        );
        assert_eq!(checks[2].actual, "No samples");
    }

    #[test]
    fn dma_loopback_records_ack_and_each_fill_and_exports_the_results() {
        for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::open(&dir.path().join("dma.sqlite3")).unwrap();
            let address = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            let client = Profile {
                name: "DMA client".into(),
                version,
                sender: "DMA_C".into(),
                target: "DMA_B".into(),
                role: Role::Initiator,
                address,
                heartbeat: 30,
            };
            let initiator_id = store.save_profile(None, &client).unwrap();
            let acceptor_id = store
                .save_profile(
                    None,
                    &Profile {
                        name: "DMA broker".into(),
                        sender: "DMA_B".into(),
                        target: "DMA_C".into(),
                        role: Role::Acceptor,
                        ..client
                    },
                )
                .unwrap();
            let mut config = LoadConfig {
                dma: true,
                initiator_profile_ids: vec![initiator_id],
                acceptor_profile_ids: vec![acceptor_id],
                schedule: ScheduleKind::MaxBurst { count: 30 },
                warmup_secs: 0.0,
                sla: SlaTargets::default(),
                ..LoadConfig::default()
            };
            config.broker.partial_fills = 2;
            config.dma_pending_new = true;
            let mut coord = LoadCoordinator::default();
            coord.start(&store, config).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord.is_running() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let rep = coord.status().latest_report.unwrap();
            assert_eq!(rep.funnel.acked, 30);
            assert_eq!(rep.funnel.full_fills, 30);
            assert_dma_exports(&rep);
            let (_, _, bytes) = report::export_report(&store, &rep.id, "advanced").unwrap();
            assert!(
                String::from_utf8(bytes)
                    .unwrap()
                    .contains("Fill return</td><td>90</td>")
            );
            let saved = report::list_reports(&store).unwrap();
            assert_eq!(saved[0].dma.as_ref().unwrap().fill_return.count, 90);
        }
    }

    fn assert_dma_exports(rep: &BenchmarkReport) {
        let dma = rep.dma.as_ref().unwrap();
        assert_eq!(dma.order_forward.count, 30);
        assert_eq!(dma.ack_return.count, 30);
        assert_eq!(dma.fill_return.count, 90);
        assert_eq!(dma.pending_new.as_ref().unwrap().count, 0);
        assert_eq!((dma.matched, dma.submitted), (150, 150));
        assert_eq!(
            dma.charts[2].seconds.iter().map(|p| p.count).sum::<u64>(),
            90
        );
        let json = serde_json::to_value(dma).unwrap();
        for (key, count) in [
            ("partial_fill_return", 60),
            ("full_fill_return", 30),
            ("combined_ack", 30),
            ("broker_ack", 30),
            ("broker_first_fill", 30),
            ("broker_full_fill", 30),
        ] {
            assert_eq!(json[key]["count"], count, "{key}");
        }
        assert!(
            !dma.diagnostics.has_errors(),
            "{}",
            dma.diagnostics.summary()
        );
        let csv = report::render_csv_report(rep);
        assert!(csv.contains("dma_partial_fill_return,60,"));
        assert!(csv.contains("dma_combined_ack,30,"));
        assert!(csv.contains("broker_first_fill,30,"));
        assert!(!csv.contains("replace_to_ack"));
        assert!(csv.contains("dma_order_forward,30,"));
        assert!(csv.contains("dma_ack_return,30,"));
        assert!(csv.contains("dma_fill_return,90,"));
        let html = report::render_html_report(rep);
        for (name, _) in dma.latencies() {
            assert!(html.contains(name));
        }
        assert!(html.contains("DMA correlation: complete"));
        assert!(html.contains("Matched 150/150"));
        assert!(html.contains("DMA p99 (µs) by receipt second"));
        assert!(!html.contains("Replace → Ack"));
        assert!(html.find("DMA order forward").unwrap() < html.find("New → Ack").unwrap());
        let mut legacy = serde_json::to_value(rep).unwrap();
        legacy.as_object_mut().unwrap().remove("dma");
        assert!(
            serde_json::from_value::<BenchmarkReport>(legacy)
                .unwrap()
                .dma
                .is_none()
        );
    }

    #[test]
    fn delayed_replace_and_fill_lifecycle_leaves_zero_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("load_rep.sqlite3")).unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let acc = store
            .save_profile(
                None,
                &Profile {
                    name: "DelayedBroker".into(),
                    version: Version::Fix44,
                    sender: "DBRK".into(),
                    target: "DCLI".into(),
                    role: Role::Acceptor,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();
        let init = store
            .save_profile(
                None,
                &Profile {
                    name: "DelayedClient".into(),
                    version: Version::Fix44,
                    sender: "DCLI".into(),
                    target: "DBRK".into(),
                    role: Role::Initiator,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();

        let mut cfg = LoadConfig {
            name: "Delayed Replace + Fill Lifecycle".into(),
            initiator_profile_ids: vec![init],
            acceptor_profile_ids: vec![acc],
            schedule: ScheduleKind::MaxBurst { count: 40 },
            warmup_secs: 0.0,
            drain_timeout_secs: 4.0,
            ..LoadConfig::default()
        };
        cfg.orders.replace_pct = 50;
        cfg.orders.cancel_pct = 25;
        cfg.broker.partial_fills = 1;
        cfg.broker.venue_delay_min_us = 2_000;
        cfg.broker.venue_delay_max_us = 3_000;

        let mut coord = LoadCoordinator::default();
        coord.start(&store, cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let st = coord.status();
        assert!(!st.running);
        let rep = st.latest_report.expect("expected report");
        assert_eq!(rep.funnel.orders_sent, 40);
        assert_eq!(rep.funnel.unacked_or_orphan, 0);
        assert!(rep.funnel.replaces_acked > 0);
    }

    #[test]
    fn run_identity_tags_are_unique_compact_and_monotonic() {
        assert_eq!(encode_base36(0), "0");
        assert_eq!(encode_base36(35), "Z");
        assert_eq!(encode_base36(36), "10");
        let max_b36 = encode_base36(u64::MAX);
        assert!(max_b36.len() <= 13);
        assert!(
            max_b36
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
        );

        let same_ms_1 = RunIdentity::new(1_797_233_488_000, 1);
        let same_ms_2 = RunIdentity::new(1_797_233_488_000, 2);
        let next_ms_1 = RunIdentity::new(1_797_233_488_001, 1);
        assert_ne!(same_ms_1.tag, same_ms_2.tag);
        assert_ne!(same_ms_1.tag, next_ms_1.tag);
        assert_ne!(same_ms_1.report_id(), same_ms_2.report_id());
        assert!(same_ms_1.report_id() < same_ms_2.report_id());
        assert!(same_ms_2.report_id() < next_ms_1.report_id());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sequential_runs_never_reuse_cl_ord_ids_against_persistent_counterparty() {
        use std::collections::HashSet;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer_profile = Profile {
            name: "PersistentOMS".into(),
            version: Version::Fix44,
            sender: "OMS".into(),
            target: "LOADCLI".into(),
            role: Role::Acceptor,
            address: addr,
            heartbeat: 30,
        };

        // Persistent opposite system that stays up across all 3 runs and rejects duplicate ClOrdIDs.
        let peer_handle = thread::spawn(move || {
            let mut seq = fix_session::SequenceNumbers::default();
            let mut seen_cl_ord_ids: HashSet<String> = HashSet::new();
            let mut total_requests = 0usize;
            let mut duplicate_ids = 0usize;
            let mut exec_seq = 0u64;
            let mut order_seq = 0u64;

            for _ in 0..3 {
                let (std_stream, _) = listener.accept().unwrap();
                std_stream.set_nonblocking(true).unwrap();
                let stream = mio::net::TcpStream::from_std(std_stream);
                let mut link = wire::FastLink::new(
                    stream,
                    &peer_profile,
                    seq,
                    BatchingConfig {
                        batch_size: 1,
                        busy_poll: false,
                        ..BatchingConfig::default()
                    },
                )
                .unwrap();
                let mut receiver = wire::Receiver::new();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !link.is_disconnected() && Instant::now() < deadline {
                    let closed = receiver
                        .read_and_process(&mut link, |msg_type, fields, link_ref| {
                            if !matches!(msg_type, b"D" | b"G" | b"F") {
                                return Ok(());
                            }
                            total_requests += 1;
                            let cl_id = wire::tag_str(fields, 11).unwrap_or_default().to_owned();
                            let orig_id = wire::tag_str(fields, 41).unwrap_or_default().to_owned();
                            let sym = wire::tag_str(fields, 55).unwrap_or("AAPL").to_owned();
                            let side = wire::tag_str(fields, 54).unwrap_or("1").to_owned();
                            let qty = wire::tag_str(fields, 38).unwrap_or("100").to_owned();

                            exec_seq += 1;
                            let exec_id = format!("OMS-EX-{exec_seq}");
                            if !seen_cl_ord_ids.insert(cl_id.clone()) {
                                duplicate_ids += 1;
                                link_ref.queue_app_frame(b"8", |body, _| {
                                    body.field(37, b"NONE");
                                    body.field(11, cl_id.as_bytes());
                                    body.field(17, exec_id.as_bytes());
                                    body.field(150, b"8");
                                    body.field(39, b"8");
                                    body.field(103, b"6");
                                    body.field(55, sym.as_bytes());
                                    body.field(54, side.as_bytes());
                                    body.field(38, qty.as_bytes());
                                    body.field(151, b"0");
                                    body.field(14, b"0");
                                    body.field(6, b"0");
                                    body.field(58, b"Duplicate ClOrdID");
                                })?;
                                return Ok(());
                            }

                            order_seq += 1;
                            let ord_id = format!("OMS-ORD-{order_seq}");
                            let (exec_type, ord_status, leaves) = match msg_type {
                                b"D" => (b"0".as_slice(), b"0".as_slice(), qty.as_bytes()),
                                b"G" => (b"5".as_slice(), b"5".as_slice(), qty.as_bytes()),
                                _ => (b"4".as_slice(), b"4".as_slice(), b"0".as_slice()),
                            };
                            link_ref.queue_app_frame(b"8", |body, _| {
                                body.field(37, ord_id.as_bytes());
                                body.field(11, cl_id.as_bytes());
                                if !orig_id.is_empty() {
                                    body.field(41, orig_id.as_bytes());
                                }
                                body.field(17, exec_id.as_bytes());
                                body.field(150, exec_type);
                                body.field(39, ord_status);
                                body.field(55, sym.as_bytes());
                                body.field(54, side.as_bytes());
                                body.field(38, qty.as_bytes());
                                body.field(151, leaves);
                                body.field(14, b"0");
                                body.field(6, b"0");
                            })?;
                            Ok(())
                        })
                        .unwrap();
                    let _ = link.flush_tx();
                    if closed {
                        break;
                    }
                    link.poll_once(Duration::from_millis(5)).unwrap();
                }
                let _ = link.flush_tx();
                seq = link.session.sequence_numbers();
            }
            (seen_cl_ord_ids, total_requests, duplicate_ids)
        });

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("seq_runs.sqlite3");
        let mut store = Store::open(&db_path).unwrap();
        let init_id = store
            .save_profile(
                None,
                &Profile {
                    name: "LoadClient".into(),
                    version: Version::Fix44,
                    sender: "LOADCLI".into(),
                    target: "OMS".into(),
                    role: Role::Initiator,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();

        let cfg = LoadConfig {
            name: "Sequential Idempotency Check".into(),
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: Vec::new(),
            schedule: ScheduleKind::MaxBurst { count: 20 },
            warmup_secs: 0.0,
            drain_timeout_secs: 5.0,
            batching: BatchingConfig {
                batch_size: 8,
                busy_poll: false,
                ..BatchingConfig::default()
            },
            orders: OrderMixConfig {
                replace_pct: 50,
                cancel_pct: 100,
                replace_trigger: LifecycleTrigger::OnAck,
                cancel_trigger: LifecycleTrigger::OnAck,
                ..OrderMixConfig::default()
            },
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };

        let mut coord = LoadCoordinator::default();
        for run_idx in 0..3 {
            if run_idx == 2 {
                // Reopen database and coordinator to simulate restarting FIXTester without restarting the OMS.
                drop(coord);
                drop(store);
                store = Store::open(&db_path).unwrap();
                coord = LoadCoordinator::default();
            }
            coord.start(&store, cfg.clone()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord.is_running() {
                assert!(Instant::now() < deadline, "run {run_idx} timed out");
                thread::sleep(Duration::from_millis(10));
            }
            let st = coord.status();
            assert!(
                st.last_error.is_none(),
                "run {run_idx}: {:?}",
                st.last_error
            );
            let rep = st.latest_report.expect("expected report");
            assert_eq!(rep.funnel.orders_sent, 20, "run {run_idx}");
            assert_eq!(rep.funnel.acked, 20, "run {run_idx}");
            assert_eq!(rep.funnel.cancels_acked, 20, "run {run_idx}");
            assert!(rep.funnel.replaces_acked > 0, "run {run_idx}");
            assert_eq!(
                rep.funnel.rejected, 0,
                "run {run_idx}: {:?}",
                rep.reject_reasons
            );
            assert_eq!(rep.funnel.unacked_or_orphan, 0, "run {run_idx}");
            assert_eq!(rep.sessions[0].seq_gaps, 0, "run {run_idx}");
        }

        let (seen_ids, total_requests, duplicate_ids) = peer_handle.join().unwrap();
        assert_eq!(duplicate_ids, 0);
        assert_eq!(seen_ids.len(), total_requests);
        assert!(
            total_requests > 120,
            "expected New + Replace + Cancel across 3 runs, got {total_requests}"
        );
        assert_eq!(report::list_reports(&store).unwrap().len(), 3);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sequential_broker_runs_never_reuse_order_or_exec_ids() {
        use std::collections::HashSet;

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("broker_seq.sqlite3")).unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let acc_id = store
            .save_profile(
                None,
                &Profile {
                    name: "PersistentBrokerProfile".into(),
                    version: Version::Fix44,
                    sender: "FASTBRK".into(),
                    target: "EXTOMS".into(),
                    role: Role::Acceptor,
                    address: addr,
                    heartbeat: 30,
                },
            )
            .unwrap();

        let client_profile = Profile {
            name: "ExtOMS".into(),
            version: Version::Fix44,
            sender: "EXTOMS".into(),
            target: "FASTBRK".into(),
            role: Role::Initiator,
            address: addr,
            heartbeat: 30,
        };

        let cfg = LoadConfig {
            name: "Broker Unique IDs".into(),
            initiator_profile_ids: Vec::new(),
            acceptor_profile_ids: vec![acc_id],
            warmup_secs: 0.0,
            drain_timeout_secs: 3.0,
            batching: BatchingConfig {
                batch_size: 1,
                busy_poll: false,
                ..BatchingConfig::default()
            },
            broker: FastBrokerConfig {
                auto_ack: true,
                partial_fills: 1,
                full_fill_remainder: true,
                ..FastBrokerConfig::default()
            },
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };

        let mut coord = LoadCoordinator::default();
        let mut client_seq = fix_session::SequenceNumbers::default();
        let mut all_order_ids: HashSet<String> = HashSet::new();
        let mut all_exec_ids: HashSet<String> = HashSet::new();

        for run_idx in 0..2 {
            coord.start(&store, cfg.clone()).unwrap();
            let stream = {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match wire::connect_nonblocking(addr, Duration::from_millis(200)) {
                        Ok(s) => break s,
                        Err(_) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("failed to connect on run {run_idx}: {e}"),
                    }
                }
            };
            let mut link = wire::FastLink::new(
                stream,
                &client_profile,
                client_seq,
                BatchingConfig {
                    batch_size: 1,
                    busy_poll: false,
                    ..BatchingConfig::default()
                },
            )
            .unwrap();
            let mut receiver = wire::Receiver::new();
            let logon_deadline = Instant::now() + Duration::from_secs(5);
            while !link.is_active() && Instant::now() < logon_deadline {
                link.poll_once(Duration::from_millis(5)).unwrap();
                receiver
                    .read_and_process(&mut link, |_, _, _| Ok(()))
                    .unwrap();
                link.flush_tx().unwrap();
            }
            assert!(link.is_active(), "run {run_idx} did not reach Active");

            for idx in 1..=10u64 {
                let cl_id = format!("EXT-{run_idx}-{idx}");
                link.queue_app_frame(b"D", |body, ts| {
                    body.field(11, cl_id.as_bytes());
                    body.field(55, b"AAPL");
                    body.field(54, b"1");
                    body.field(60, ts);
                    body.field(38, b"100");
                    body.field(40, b"2");
                    body.field(44, b"190.00");
                })
                .unwrap();
            }
            link.flush_tx().unwrap();

            let mut run_order_ids: HashSet<String> = HashSet::new();
            let mut run_exec_count = 0usize;
            let reply_deadline = Instant::now() + Duration::from_secs(5);
            while run_exec_count < 30 && Instant::now() < reply_deadline {
                link.poll_once(Duration::from_millis(5)).unwrap();
                let closed = receiver
                    .read_and_process(&mut link, |msg_type, fields, _| {
                        if msg_type == b"8" {
                            run_exec_count += 1;
                            let ord_id = wire::tag_str(fields, 37).unwrap().to_owned();
                            let exec_id = wire::tag_str(fields, 17).unwrap().to_owned();
                            assert!(
                                all_exec_ids.insert(exec_id.clone()),
                                "duplicate ExecID across runs: {exec_id}"
                            );
                            run_order_ids.insert(ord_id);
                        }
                        Ok(())
                    })
                    .unwrap();
                assert!(!closed, "broker closed early on run {run_idx}");
            }
            assert_eq!(run_exec_count, 30, "run {run_idx}");
            assert_eq!(run_order_ids.len(), 10, "run {run_idx}");
            for ord_id in run_order_ids {
                assert!(
                    all_order_ids.insert(ord_id.clone()),
                    "duplicate OrderID across runs: {ord_id}"
                );
            }

            let no_abort = AtomicBool::new(false);
            link.logout_and_wait(&mut receiver, &no_abort);
            client_seq = link.session.sequence_numbers();
            drop(link);

            coord.stop(false);
            let stop_deadline = Instant::now() + Duration::from_secs(5);
            while coord.is_running() {
                assert!(
                    Instant::now() < stop_deadline,
                    "broker run {run_idx} did not stop"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let st = coord.status();
            assert!(
                st.last_error.is_none(),
                "run {run_idx}: {:?}",
                st.last_error
            );
            let rep = st.latest_report.expect("expected broker report");
            assert_eq!(rep.sessions[0].seq_gaps, 0, "run {run_idx}");
        }

        assert_eq!(all_order_ids.len(), 20);
        assert_eq!(all_exec_ids.len(), 60);
        assert_eq!(report::list_reports(&store).unwrap().len(), 2);
    }
}
