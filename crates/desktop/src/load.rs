//! High-throughput FIX Load Generator, Fast-Broker Simulator, and Benchmarking Coordinator.

mod advanced;
pub mod broker;
pub mod capacity;
pub(crate) mod charts;
pub mod config;
mod dma;
mod dma_chart;
pub mod globals;
pub mod initiator;
mod interval;
mod ladder;
mod measurements;
pub mod metrics;
pub mod report;
pub mod wire;

use std::collections::{BTreeMap, HashSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fix_session::Role;
use serde::{Deserialize, Serialize};

use crate::model::now;
use crate::store::{SavedProfile, Store};
use crate::{Result, invalid, logging};

pub use config::{
    BatchingConfig, BrokerCancelPolicy, BrokerReplacePolicy, CaptureMode, FastBrokerConfig,
    InjectionMode, LifecycleTrigger, LoadConfig, LoadPreset, OrderMixConfig, PartialSplit,
    ScheduleKind, SideMix, SlaTargets, builtin_load_presets,
};
pub use dma::{DmaDiagnostics, DmaReport};
pub use dma_chart::{DMA_COLORS, DmaChart, DmaPlot, DmaPoint};
pub use globals::{LoadGlobals, LoadGlobalsBook};
pub use metrics::{
    BenchmarkReport, BenchmarkWarning, HistogramBucket, OrderFunnel, Quantiles, SessionStats,
    SlaCheck, StepSummary, TailPoint, TimeSeriesPoint, WarningSeverity, fmt_secs, fmt_time_delta,
    fmt_us,
};

use broker::{
    BrokerCommand, BrokerOutcome, BrokerRunJob, run_broker_worker, run_persistent_broker_loop,
};
use initiator::{
    InitiatorCommand, InitiatorOutcome, InitiatorRunJob, LiveCounters, STAGE_CONNECTING,
    STAGE_DRAINING, STAGE_SENDING, STAGE_WAITING_BROKER, STAGE_WARMUP, run_initiator_worker,
    run_persistent_initiator_loop,
};
use metrics::{
    SlaInputs, WorkerHistograms, build_log_buckets, build_tail_curve, detect_warnings,
    evaluate_sla, extract_quantiles, run_status,
};

/// Live connection state of a persistent Load Studio FIX session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoadSessionSnapshot {
    pub profile_id: i64,
    pub name: String,
    pub role: String,
    pub address: String,
    pub state: String,
    pub active: bool,
    pub next_sender: u64,
    pub next_target: u64,
    pub error: Option<String>,
}

impl LoadSessionSnapshot {
    /// One line when the session becomes active or stops being active. A retry each second while
    /// the peer is down stays at `debug`.
    fn log_change(&self, state: &str, active: bool, error: Option<&str>) {
        let (id, address, error) = (self.profile_id, &self.address, error.unwrap_or("no error"));
        if active && !self.active {
            tracing::info!(target: logging::LOAD, "Load session {id} logged on ({address})");
        } else if self.active && !active && error == "no error" {
            tracing::info!(target: logging::LOAD, "Load session {id} disconnected");
        } else if self.active && !active {
            tracing::warn!(target: logging::LOAD, "Load session {id} lost its connection: {error}");
        } else if self.state != state {
            tracing::debug!(target: logging::LOAD, "Load session {id}: {state}, {error}");
        }
    }
}

/// Per-symbol outcome from a manual Smoke Test / warm-up run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeOrderResult {
    pub profile_id: i64,
    pub session_name: String,
    pub symbol: String,
    pub cl_ord_id: String,
    pub side: String,
    pub qty: u64,
    pub price: Option<String>,
    pub status: String,
    pub ack_us: Option<u64>,
    pub fill_us: Option<u64>,
    pub dma_forward_us: Option<u64>,
    pub dma_ack_return_us: Option<u64>,
    pub dma_fill_return_us: Option<u64>,
    pub dma_matched: bool,
    #[serde(default)]
    pub dma_translated: bool,
    #[serde(default)]
    pub broker_cl_ord_id: Option<String>,
    pub reject_reason: Option<String>,
}

/// Result of a manual Smoke Test (1 test order per configured symbol).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeTestReport {
    pub started_ms: u64,
    pub duration_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_secs: Option<f64>,
    pub passed: bool,
    pub summary: String,
    pub dma: bool,
    pub orders_sent: u64,
    pub acked: u64,
    pub filled: u64,
    pub rejected: u64,
    pub open_orders: u64,
    pub dma_matched: u64,
    pub dma_submitted: u64,
    pub dma_diagnostics: Option<DmaDiagnostics>,
    pub orders: Vec<SmokeOrderResult>,
    pub sessions: Vec<SessionStats>,
}

/// Shared readiness barrier so initiators wait for Fast-Broker acceptors to reach
/// FIX `State::Active` before sending any orders.
#[derive(Debug)]
pub struct BrokerReadiness {
    started: AtomicBool,
    states: Mutex<Vec<(i64, String, String, bool)>>,
}

impl BrokerReadiness {
    fn new(acceptors: &[SavedProfile]) -> Self {
        let states = acceptors
            .iter()
            .map(|p| {
                (
                    p.id,
                    p.profile.name.clone(),
                    p.profile.address.to_string(),
                    false,
                )
            })
            .collect();
        Self {
            started: AtomicBool::new(acceptors.is_empty()),
            states: Mutex::new(states),
        }
    }

    pub fn set_active(&self, profile_id: i64, active: bool) {
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut count = 0usize;
        for row in guard.iter_mut() {
            if row.0 == profile_id {
                row.3 = active;
            }
            if row.3 {
                count += 1;
            }
        }
        // A short burst can finish before another initiator observes the start.
        if count == guard.len() {
            self.started.store(true, Ordering::Release);
        }
    }

    pub fn startup_complete(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    pub fn inactive_error(&self) -> String {
        let guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let down: Vec<String> = guard
            .iter()
            .filter(|row| !row.3)
            .map(|row| format!("'{}' ({})", row.1, row.2))
            .collect();
        if down.is_empty() {
            "Broker connection is not active. No orders were sent.".into()
        } else {
            format!(
                "Broker acceptor {} is not connected (no active FIX session). Ensure the peer/OMS is connected before running. No orders were sent.",
                down.join(", ")
            )
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadStatus {
    pub active_profile_ids: Vec<i64>,
    pub connected_profile_ids: Vec<i64>,
    pub sessions: Vec<LoadSessionSnapshot>,
    pub running: bool,
    pub smoke_running: bool,
    pub dma: bool,
    pub phase: String,
    pub waiting_for: String,
    pub elapsed_secs: f64,
    pub drain_elapsed_secs: f64,
    pub idle_secs: f64,
    pub drain_timeout_secs: f64,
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
    pub dma_forward_matched: u64,
    pub dma_ack_matched: u64,
    pub dma_fill_matched: u64,
    pub current_rate: f64,
    pub latest_p50_us: u64,
    pub latest_p99_us: u64,
    pub latest_p99_9_us: u64,
    /// Capacity Ladder rows of the running Step Ladder, one for each finished step.
    pub capacity_ladder: Vec<StepSummary>,
    /// Max sustained rate so far, when the steps drain and so have final verdicts.
    pub capacity: Option<capacity::Capacity>,
    pub latest_report: Option<BenchmarkReport>,
    pub latest_smoke: Option<SmokeTestReport>,
    pub last_error: Option<String>,
}

impl Default for LoadStatus {
    fn default() -> Self {
        Self {
            active_profile_ids: Vec::new(),
            connected_profile_ids: Vec::new(),
            sessions: Vec::new(),
            running: false,
            smoke_running: false,
            dma: false,
            phase: "Idle".into(),
            waiting_for: String::new(),
            elapsed_secs: 0.0,
            drain_elapsed_secs: 0.0,
            idle_secs: 0.0,
            drain_timeout_secs: 0.0,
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
            dma_forward_matched: 0,
            dma_ack_matched: 0,
            dma_fill_matched: 0,
            current_rate: 0.0,
            latest_p50_us: 0,
            latest_p99_us: 0,
            latest_p99_9_us: 0,
            capacity_ladder: Vec::new(),
            capacity: None,
            latest_report: None,
            latest_smoke: None,
            last_error: None,
        }
    }
}

#[derive(Debug)]
struct ActiveRun {
    started: Instant,
    planned_orders: u64,
    warmup_secs: f64,
    drain_timeout_secs: f64,
    dma: bool,
    broker_expected: bool,
    smoke_mode: bool,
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
    latest_smoke: Option<SmokeTestReport>,
    last_error: Option<String>,
}

#[derive(Debug)]
struct PersistentInitiator {
    profile_id: i64,
    cmd_tx: mpsc::Sender<InitiatorCommand>,
    state: Arc<Mutex<LoadSessionSnapshot>>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct PersistentBroker {
    profile_id: i64,
    cmd_tx: mpsc::Sender<BrokerCommand>,
    state: Arc<Mutex<LoadSessionSnapshot>>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct PersistentPool {
    initiator_ids: Vec<i64>,
    acceptor_ids: Vec<i64>,
    initiators: Vec<PersistentInitiator>,
    brokers: Vec<PersistentBroker>,
    shutdown: Arc<AtomicBool>,
}

impl PersistentPool {
    fn profile_ids(&self) -> Vec<i64> {
        let mut ids = Vec::with_capacity(self.initiator_ids.len() + self.acceptor_ids.len());
        ids.extend_from_slice(&self.initiator_ids);
        ids.extend_from_slice(&self.acceptor_ids);
        ids
    }

    fn matches(&self, init_ids: &[i64], acc_ids: &[i64]) -> bool {
        same_id_set(&self.initiator_ids, init_ids) && same_id_set(&self.acceptor_ids, acc_ids)
    }

    fn snapshots(&self) -> Vec<LoadSessionSnapshot> {
        let mut out = Vec::with_capacity(self.initiators.len() + self.brokers.len());
        for i in &self.initiators {
            out.push(
                i.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );
        }
        for b in &self.brokers {
            out.push(
                b.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );
        }
        out
    }

    fn all_active(&self) -> bool {
        self.snapshots().iter().all(|s| s.active)
    }

    fn inactive_error(&self) -> String {
        let not_ready: Vec<String> = self
            .snapshots()
            .into_iter()
            .filter(|s| !s.active)
            .map(|s| {
                let err_suffix = s.error.as_deref().map_or_default(|e| format!(": {e}"));
                format!(
                    "{} '{}' ({}) is {}{}",
                    s.role, s.name, s.address, s.state, err_suffix
                )
            })
            .collect();
        if not_ready.is_empty() {
            "Not all FIX sessions are Active.".into()
        } else {
            format!(
                "Cannot run: {} (not Active). Wait for FIX Logon before running. No orders were sent.",
                not_ready.join("; ")
            )
        }
    }

    fn dispatch_handles(&self) -> (Vec<InitDispatch>, Vec<BrokerDispatch>) {
        let inits = self
            .initiators
            .iter()
            .map(|i| (i.profile_id, i.cmd_tx.clone(), Arc::clone(&i.state)))
            .collect();
        let brokers = self
            .brokers
            .iter()
            .map(|b| (b.profile_id, b.cmd_tx.clone(), Arc::clone(&b.state)))
            .collect();
        (inits, brokers)
    }

    fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        for i in &mut self.initiators {
            if let Some(h) = i.handle.take() {
                let _ = h.join();
            }
        }
        for b in &mut self.brokers {
            if let Some(h) = b.handle.take() {
                let _ = h.join();
            }
        }
    }
}

type InitDispatch = (
    i64,
    mpsc::Sender<InitiatorCommand>,
    Arc<Mutex<LoadSessionSnapshot>>,
);
type BrokerDispatch = (
    i64,
    mpsc::Sender<BrokerCommand>,
    Arc<Mutex<LoadSessionSnapshot>>,
);

fn same_id_set(a: &[i64], b: &[i64]) -> bool {
    let sa: HashSet<i64> = a.iter().copied().collect();
    let sb: HashSet<i64> = b.iter().copied().collect();
    sa == sb
}

/// Manages the lifecycle of a coordinated multi-session load/benchmark run
/// and optional persistent live Load Studio FIX sessions.
#[derive(Debug, Default)]
pub struct LoadCoordinator {
    active: Option<ActiveRun>,
    pool: Option<PersistentPool>,
    result: Arc<Mutex<SharedResult>>,
}

fn log_verdict(state: &str, report: &BenchmarkReport) {
    let (verdict, funnel) = (&report.status, &report.funnel);
    let (sent, acked, rejected) = (funnel.orders_sent, funnel.acked, funnel.rejected);
    for step in &report.capacity_ladder {
        tracing::debug!(
            target: logging::LOAD,
            "Step {}: target {}/s, achieved {:.0}/s, {} orders sent, {} rejected, p99 {} us",
            step.step_index, step.target_rate, step.achieved_rate, step.orders_sent, step.rejects, step.p99_us
        );
    }
    if report.succeeded() || state == "aborted" {
        tracing::info!(target: logging::LOAD, "Load test {state}: {verdict}, {sent} orders sent, {acked} acknowledged, {rejected} rejected");
    } else {
        tracing::warn!(target: logging::LOAD, "Load test {state}: {verdict}, {sent} orders sent, {acked} acknowledged, {rejected} rejected");
    }
}

impl LoadCoordinator {
    pub fn is_running(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.done.load(Ordering::Acquire))
    }

    pub fn has_connected_sessions(&self) -> bool {
        self.pool.is_some()
    }

    pub fn connected_profile_ids(&self) -> Vec<i64> {
        self.pool
            .as_ref()
            .map_or_else(Vec::new, PersistentPool::profile_ids)
    }

    pub fn uses_profile(&self, id: i64) -> bool {
        let in_active = self
            .active
            .as_ref()
            .is_some_and(|a| !a.done.load(Ordering::Acquire) && a.active_profile_ids.contains(&id));
        let in_pool = self
            .pool
            .as_ref()
            .is_some_and(|p| p.initiator_ids.contains(&id) || p.acceptor_ids.contains(&id));
        in_active || in_pool
    }

    pub fn fingerprint(&self) -> u64 {
        let mut fp = 0u64;
        if let Some(active) = &self.active {
            let done = u64::from(active.done.load(Ordering::Acquire));
            let stage = u64::from(active.live.stage.load(Ordering::Relaxed));
            let sent = active.live.orders_sent.load(Ordering::Relaxed);
            let acked = active.live.acked.load(Ordering::Relaxed);
            let partials = active.live.partial_fills.load(Ordering::Relaxed);
            let fills = active.live.full_fills.load(Ordering::Relaxed);
            let rej = active.live.rejected.load(Ordering::Relaxed);
            let brk_rx = active.live.broker_received.load(Ordering::Relaxed);
            let brk = active.live.broker_sent.load(Ordering::Relaxed);
            let dma_fwd = active.live.dma_forward_matched.load(Ordering::Relaxed);
            let dma_ack = active.live.dma_ack_matched.load(Ordering::Relaxed);
            let dma_fill = active.live.dma_fill_matched.load(Ordering::Relaxed);
            let drain_tick = if done == 0 && stage == u64::from(STAGE_DRAINING) {
                active.started.elapsed().as_secs()
            } else {
                0
            };
            fp = fp
                .wrapping_add(done.wrapping_mul(131))
                .wrapping_add(stage.wrapping_mul(53))
                .wrapping_add(sent.wrapping_mul(31))
                .wrapping_add(acked.wrapping_mul(17))
                .wrapping_add(partials.wrapping_mul(11))
                .wrapping_add(fills.wrapping_mul(7))
                .wrapping_add(rej.wrapping_mul(19))
                .wrapping_add(brk_rx.wrapping_mul(23))
                .wrapping_add(brk.wrapping_mul(3))
                .wrapping_add(dma_fwd.wrapping_mul(37))
                .wrapping_add(dma_ack.wrapping_mul(41))
                .wrapping_add(dma_fill.wrapping_mul(43))
                .wrapping_add(drain_tick.wrapping_mul(59));
        }
        if let Some(pool) = &self.pool {
            for snap in pool.snapshots() {
                fp = fp
                    .wrapping_mul(31)
                    .wrapping_add(snap.profile_id.cast_unsigned())
                    .wrapping_add(u64::from(snap.active).wrapping_mul(97))
                    .wrapping_add(snap.next_sender.wrapping_mul(13))
                    .wrapping_add(snap.next_target.wrapping_mul(7))
                    .wrapping_add(snap.state.len() as u64);
            }
        }
        fp
    }

    /// Connects the selected profiles into persistent Load Studio FIX sessions that stay
    /// Active across repeated Smoke Tests and Load Tests without disconnecting.
    #[allow(clippy::too_many_lines)]
    pub fn connect_sessions(
        &mut self,
        store: &Store,
        initiator_ids: &[i64],
        acceptor_ids: &[i64],
    ) -> Result<()> {
        if self.is_running() {
            return Err(invalid(
                "Stop the active load test before changing sessions.",
            ));
        }
        if initiator_ids.is_empty() && acceptor_ids.is_empty() {
            return Err(invalid(
                "Select at least one Initiator or Fast-Broker Acceptor session.",
            ));
        }
        for &id in initiator_ids.iter().chain(acceptor_ids) {
            store.lab.available(id)?;
        }
        if let Some(pool) = &self.pool
            && pool.matches(initiator_ids, acceptor_ids)
        {
            return Ok(());
        }
        self.disconnect_sessions();

        let all_profiles = store.profiles()?;
        let initiators = collect_profiles(&all_profiles, initiator_ids, Role::Initiator)?;
        let acceptors = collect_profiles(&all_profiles, acceptor_ids, Role::Acceptor)?;
        let auto_match_map = store.load_profile_auto_match().unwrap_or_default();
        let shutdown = Arc::new(AtomicBool::new(false));

        // 1. Spawn persistent brokers first and wait for TcpListener::bind.
        let mut brokers = Vec::with_capacity(acceptors.len());
        let mut ready_rxs = Vec::with_capacity(acceptors.len());
        let mut acc_ids_clean = Vec::with_capacity(acceptors.len());
        for saved in acceptors {
            let cp = store.checkpoint(saved.id)?;
            let auto_match = auto_match_map.get(&saved.id).copied().unwrap_or(false);
            let (ready_tx, ready_rx) = mpsc::channel();
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let state = Arc::new(Mutex::new(LoadSessionSnapshot {
                profile_id: saved.id,
                name: saved.profile.name.clone(),
                role: "Acceptor".into(),
                address: saved.profile.address.to_string(),
                state: "Listening".into(),
                active: false,
                next_sender: cp.seq.next_sender,
                next_target: cp.seq.next_target,
                error: None,
            }));
            let state_c = Arc::clone(&state);
            let shutdown_c = Arc::clone(&shutdown);
            let open_store = store.connector();
            let pid = saved.id;
            let handle = thread::Builder::new()
                .name(format!("fix-load-pbrk-{pid}"))
                .spawn(move || {
                    run_persistent_broker_loop(
                        &saved,
                        cp.seq,
                        auto_match,
                        open_store,
                        &ready_tx,
                        &cmd_rx,
                        &state_c,
                        &shutdown_c,
                    );
                })?;
            acc_ids_clean.push(pid);
            ready_rxs.push(ready_rx);
            brokers.push(PersistentBroker {
                profile_id: pid,
                cmd_tx,
                state,
                handle: Some(handle),
            });
        }

        let bind_deadline = Instant::now() + Duration::from_secs(3);
        let mut bind_err: Option<crate::Error> = None;
        for rx in ready_rxs {
            let rem = bind_deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    bind_err = Some(err);
                    break;
                }
                Err(_) => {
                    bind_err = Some(invalid("Timed out binding broker listener."));
                    break;
                }
            }
        }
        if let Some(err) = bind_err {
            shutdown.store(true, Ordering::Relaxed);
            for mut b in brokers {
                if let Some(h) = b.handle.take() {
                    let _ = h.join();
                }
            }
            return Err(err);
        }

        // 2. Spawn persistent initiators.
        let mut init_handles = Vec::with_capacity(initiators.len());
        let mut init_ids_clean = Vec::with_capacity(initiators.len());
        for saved in initiators {
            let cp = store.checkpoint(saved.id)?;
            let auto_match = auto_match_map.get(&saved.id).copied().unwrap_or(false);
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let state = Arc::new(Mutex::new(LoadSessionSnapshot {
                profile_id: saved.id,
                name: saved.profile.name.clone(),
                role: "Initiator".into(),
                address: saved.profile.address.to_string(),
                state: "Connecting".into(),
                active: false,
                next_sender: cp.seq.next_sender,
                next_target: cp.seq.next_target,
                error: None,
            }));
            let state_c = Arc::clone(&state);
            let shutdown_c = Arc::clone(&shutdown);
            let open_store = store.connector();
            let pid = saved.id;
            let handle = thread::Builder::new()
                .name(format!("fix-load-pinit-{pid}"))
                .spawn(move || {
                    run_persistent_initiator_loop(
                        &saved,
                        cp.seq,
                        auto_match,
                        open_store,
                        &cmd_rx,
                        &state_c,
                        &shutdown_c,
                    );
                })?;
            init_ids_clean.push(pid);
            init_handles.push(PersistentInitiator {
                profile_id: pid,
                cmd_tx,
                state,
                handle: Some(handle),
            });
        }

        let pool = PersistentPool {
            initiator_ids: init_ids_clean,
            acceptor_ids: acc_ids_clean,
            initiators: init_handles,
            brokers,
            shutdown,
        };
        // Briefly allow fast local/loopback FIX Logons to settle to Active before returning.
        let settle = Instant::now() + Duration::from_millis(250);
        while Instant::now() < settle && !pool.all_active() {
            thread::sleep(Duration::from_millis(10));
        }
        self.pool = Some(pool);
        {
            let mut res = self
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            res.last_error = None;
        }
        Ok(())
    }

    pub fn disconnect_sessions(&mut self) {
        if self.is_running() {
            self.stop(true);
            if let Some(active) = &mut self.active
                && let Some(h) = active.handle.take()
            {
                let _ = h.join();
            }
        }
        if let Some(mut pool) = self.pool.take() {
            pool.shutdown();
        }
    }

    /// Runs a manual Smoke Test: sends 1 order for each unique configured symbol
    /// to verify FIX connectivity, order routing, and DMA correlation before a full benchmark.
    /// Keeps sessions connected afterwards so full load tests can run immediately without Clean Restart.
    #[allow(clippy::too_many_lines)]
    pub fn start_smoke_test(&mut self, store: &Store, config: LoadConfig) -> Result<()> {
        for &id in config
            .initiator_profile_ids
            .iter()
            .chain(&config.acceptor_profile_ids)
        {
            store.lab.available(id)?;
        }
        if self.is_running() {
            return Err(invalid(
                "A load or smoke test is already running. Stop it first.",
            ));
        }
        if config.initiator_profile_ids.is_empty() {
            return Err(invalid(
                "Select at least one Initiator session to send smoke test orders.",
            ));
        }

        // Deduplicate symbols preserving user order so each symbol gets exactly 1 order.
        let mut seen = HashSet::new();
        let unique_symbols: Vec<String> = config
            .symbol_list()
            .into_iter()
            .filter(|s| seen.insert(s.clone()))
            .collect();
        if unique_symbols.is_empty() {
            return Err(invalid("Enter at least one symbol (e.g. AAPL,MSFT)."));
        }

        let mut smoke_cfg = config;
        smoke_cfg.orders.symbols = unique_symbols.join(",");
        smoke_cfg.orders.random_symbols = false;
        smoke_cfg.orders.replace_pct = 0;
        smoke_cfg.orders.cancel_pct = 0;
        smoke_cfg.warmup_secs = 0.0;
        smoke_cfg.drain_timeout_secs = smoke_cfg.drain_timeout_secs.max(15.0);
        smoke_cfg.schedule = ScheduleKind::MaxBurst {
            count: unique_symbols.len() as u64,
        };
        smoke_cfg.injection = InjectionMode::OpenLoop;
        smoke_cfg.keep_connected = true;
        smoke_cfg.validate()?;

        let already_connected = self.pool.as_ref().is_some_and(|p| {
            p.matches(
                &smoke_cfg.initiator_profile_ids,
                &smoke_cfg.acceptor_profile_ids,
            )
        });
        if !already_connected {
            self.connect_sessions(
                store,
                &smoke_cfg.initiator_profile_ids,
                &smoke_cfg.acceptor_profile_ids,
            )?;
        }
        let Some(pool) = &self.pool else {
            return Err(invalid("Failed to initialize Load Studio sessions."));
        };
        if already_connected && !pool.all_active() {
            return Err(invalid(pool.inactive_error()));
        }

        let (init_dispatch, broker_dispatch) = pool.dispatch_handles();
        let active_profile_ids = pool.profile_ids();
        let planned_orders =
            (unique_symbols.len() as u64).saturating_mul(init_dispatch.len() as u64);
        let live = Arc::new(LiveCounters {
            dma: if smoke_cfg.dma {
                let mut tracker = dma::DmaTracker::new(dma::DMA_CAPACITY)?;
                tracker.enable_per_order();
                Some(Mutex::new(tracker))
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
            res.latest_smoke = None;
        }

        let started_ms = now().0;
        let run_serial = store.next_serial()?;
        let run = RunIdentity::new(started_ms, run_serial);
        let live_c = Arc::clone(&live);
        let stop_c = Arc::clone(&stop);
        let abort_c = Arc::clone(&abort);
        let done_c = Arc::clone(&done);

        let smoke_dma = smoke_cfg.dma;
        let smoke_drain_timeout_secs = smoke_cfg.drain_timeout_secs;
        let broker_expected = !broker_dispatch.is_empty();
        let handle = thread::Builder::new()
            .name("fix-smoke-coord".into())
            .spawn(move || {
                tracing::info!(
                    target: logging::LOAD,
                    "Smoke test starting ({} symbols, {} initiators, {} acceptors)",
                    unique_symbols.len(),
                    init_dispatch.len(),
                    broker_dispatch.len()
                );
                let outcome = execute_persistent_smoke_run(
                    connector,
                    &run,
                    &smoke_cfg,
                    &init_dispatch,
                    &broker_dispatch,
                    &live_c,
                    &stop_c,
                    &abort_c,
                );
                let mut res = result_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match outcome {
                    Ok(report) => {
                        if report.passed {
                            tracing::info!(target: logging::LOAD, "Smoke test passed: {} orders sent", report.orders_sent);
                        } else {
                            tracing::warn!(target: logging::LOAD, "Smoke test did not pass: {} orders sent, {} acknowledged, {} filled", report.orders_sent, report.acked, report.filled);
                        }
                        res.latest_smoke = Some(report);
                        res.last_error = None;
                    }
                    Err(err) => {
                        tracing::error!(target: logging::LOAD, "Smoke test failed: {err}");
                        res.last_error = Some(err.to_string());
                    }
                }
                done_c.store(true, Ordering::Release);
            })?;

        self.active = Some(ActiveRun {
            started: Instant::now(),
            planned_orders,
            warmup_secs: 0.0,
            drain_timeout_secs: smoke_drain_timeout_secs,
            dma: smoke_dma,
            broker_expected,
            smoke_mode: true,
            active_profile_ids,
            live,
            stop,
            abort,
            done,
            handle: Some(handle),
        });
        Ok(())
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

        // Determine whether to run on persistent Load Studio sessions or one-shot sessions.
        let use_pool = if let Some(pool) = &self.pool {
            if !pool.matches(&config.initiator_profile_ids, &config.acceptor_profile_ids) {
                return Err(invalid(
                    "Load sessions are connected for different profiles. Click Disconnect before changing sessions.",
                ));
            }
            if !pool.all_active() {
                return Err(invalid(pool.inactive_error()));
            }
            true
        } else if config.keep_connected {
            self.connect_sessions(
                store,
                &config.initiator_profile_ids,
                &config.acceptor_profile_ids,
            )?;
            true
        } else {
            false
        };

        if use_pool {
            return self.start_on_pool(store, config);
        }

        let all_profiles = store.profiles()?;
        let auto_match_map = store.load_profile_auto_match().unwrap_or_default();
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
            let am = auto_match_map.get(&p.id).copied().unwrap_or(false);
            init_pairs.push((p, cp.seq, am));
        }
        let mut acc_pairs = Vec::with_capacity(acceptors.len());
        for p in acceptors {
            let cp = store.checkpoint(p.id)?;
            let am = auto_match_map.get(&p.id).copied().unwrap_or(false);
            acc_pairs.push((p, cp.seq, am));
        }

        let mut active_profile_ids = Vec::with_capacity(init_pairs.len() + acc_pairs.len());
        active_profile_ids.extend(init_pairs.iter().map(|(p, _, _)| p.id));
        active_profile_ids.extend(acc_pairs.iter().map(|(p, _, _)| p.id));

        let planned_orders = config
            .schedule
            .planned_orders_per_initiator()
            .saturating_mul(init_pairs.len() as u64);
        let warmup_secs = config.warmup_secs;
        let drain_timeout_secs = config.drain_timeout_secs;
        let is_dma = config.dma;
        let broker_expected = !acc_pairs.is_empty();
        let init_ids: Vec<i64> = init_pairs.iter().map(|(p, _, _)| p.id).collect();
        let live = Arc::new(LiveCounters {
            dma: if config.dma {
                Some(Mutex::new(dma::DmaTracker::new(dma::DMA_CAPACITY)?))
            } else {
                None
            },
            ladder: ladder::LadderGate::new(&config, &init_ids),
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
                tracing::info!(
                    target: logging::LOAD,
                    "Load test starting ({} initiators, {} acceptors)",
                    init_pairs.len(),
                    acc_pairs.len()
                );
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
                        log_verdict(state, &report);
                        res.latest_report = Some(report);
                        res.last_error = None;
                    }
                    Err(err) => {
                        tracing::error!(target: logging::LOAD, "Load test failed: {err}");
                        res.last_error = Some(err.to_string());
                    }
                }
                done_c.store(true, Ordering::Release);
            })?;

        self.active = Some(ActiveRun {
            started: Instant::now(),
            planned_orders,
            warmup_secs,
            drain_timeout_secs,
            dma: is_dma,
            broker_expected,
            smoke_mode: false,
            active_profile_ids,
            live,
            stop,
            abort,
            done,
            handle: Some(handle),
        });
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn start_on_pool(&mut self, store: &Store, config: LoadConfig) -> Result<()> {
        let Some(pool) = &self.pool else {
            return Err(invalid("No persistent Load Studio sessions are connected."));
        };
        let (init_dispatch, broker_dispatch) = pool.dispatch_handles();
        let active_profile_ids = pool.profile_ids();
        let planned_orders = config
            .schedule
            .planned_orders_per_initiator()
            .saturating_mul(init_dispatch.len() as u64);
        let warmup_secs = config.warmup_secs;
        let drain_timeout_secs = config.drain_timeout_secs;
        let is_dma = config.dma;
        let broker_expected = !broker_dispatch.is_empty();
        let init_ids: Vec<i64> = init_dispatch.iter().map(|(id, _, _)| *id).collect();
        let live = Arc::new(LiveCounters {
            dma: if config.dma {
                Some(Mutex::new(dma::DmaTracker::new(dma::DMA_CAPACITY)?))
            } else {
                None
            },
            ladder: ladder::LadderGate::new(&config, &init_ids),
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
            .name("fix-load-pcoord".into())
            .spawn(move || {
                tracing::info!(
                    target: logging::LOAD,
                    "Load test starting on persistent sessions ({} initiators, {} acceptors)",
                    init_dispatch.len(),
                    broker_dispatch.len()
                );
                let outcome = execute_persistent_run(
                    connector,
                    &run,
                    &config,
                    &init_dispatch,
                    &broker_dispatch,
                    &live_c,
                    &stop_c,
                    &abort_c,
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
                        log_verdict(state, &report);
                        res.latest_report = Some(report);
                        res.last_error = None;
                    }
                    Err(err) => {
                        tracing::error!(target: logging::LOAD, "Load test failed: {err}");
                        res.last_error = Some(err.to_string());
                    }
                }
                done_c.store(true, Ordering::Release);
            })?;

        self.active = Some(ActiveRun {
            started: Instant::now(),
            planned_orders,
            warmup_secs,
            drain_timeout_secs,
            dma: is_dma,
            broker_expected,
            smoke_mode: false,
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

    #[allow(clippy::too_many_lines)]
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
        let connected_profile_ids = self.connected_profile_ids();
        let sessions = self
            .pool
            .as_ref()
            .map_or_else(Vec::new, PersistentPool::snapshots);

        let Some(active) = &self.active else {
            let (phase, waiting_for) = if sessions.is_empty() {
                ("Idle".into(), String::new())
            } else if sessions.iter().all(|s| s.active) {
                (
                    "Connected".into(),
                    "All FIX sessions are Active and ready.".into(),
                )
            } else {
                let pending: Vec<String> = sessions
                    .iter()
                    .filter(|s| !s.active)
                    .map(|s| format!("{} ({})", s.name, s.state))
                    .collect();
                (
                    "Waiting for FIX".into(),
                    format!("Waiting for FIX Logon: {}", pending.join(", ")),
                )
            };
            return LoadStatus {
                connected_profile_ids,
                sessions,
                phase,
                waiting_for,
                latest_report: shared.0,
                latest_smoke: shared.1,
                last_error: shared.2,
                ..LoadStatus::default()
            };
        };

        let running = !active.done.load(Ordering::Acquire);
        let elapsed = active.started.elapsed().as_secs_f64();
        let orders_sent = active.live.orders_sent.load(Ordering::Relaxed);
        let acked = active.live.acked.load(Ordering::Relaxed);
        let partial_fills = active.live.partial_fills.load(Ordering::Relaxed);
        let full_fills = active.live.full_fills.load(Ordering::Relaxed);
        let rejected = active.live.rejected.load(Ordering::Relaxed);
        let inflight = active.live.inflight.load(Ordering::Relaxed);
        let broker_received = active.live.broker_received.load(Ordering::Relaxed);
        let broker_sent = active.live.broker_sent.load(Ordering::Relaxed);
        let dma_forward_matched = active.live.dma_forward_matched.load(Ordering::Relaxed);
        let dma_ack_matched = active.live.dma_ack_matched.load(Ordering::Relaxed);
        let dma_fill_matched = active.live.dma_fill_matched.load(Ordering::Relaxed);
        let stage = active.live.stage.load(Ordering::Relaxed);
        let now_ms = now().0;
        let drain_started_ms = active.live.drain_started_ms.load(Ordering::Relaxed);
        let last_activity_ms = active.live.last_activity_ms.load(Ordering::Relaxed);
        #[allow(clippy::cast_precision_loss)]
        let drain_elapsed_secs = if running && drain_started_ms > 0 {
            now_ms.saturating_sub(drain_started_ms) as f64 / 1_000.0
        } else {
            0.0
        };
        #[allow(clippy::cast_precision_loss)]
        let idle_secs = if running && last_activity_ms > 0 {
            now_ms.saturating_sub(last_activity_ms) as f64 / 1_000.0
        } else {
            0.0
        };

        let phase = if !running {
            if shared
                .0
                .as_ref()
                .is_some_and(|r| r.status == metrics::ABORTED)
            {
                metrics::ABORTED.into()
            } else if !sessions.is_empty() && sessions.iter().all(|s| s.active) {
                "Connected".into()
            } else {
                "Complete".into()
            }
        } else if stage == STAGE_CONNECTING || stage == STAGE_WAITING_BROKER {
            "Waiting for FIX".into()
        } else if stage == STAGE_DRAINING || active.stop.load(Ordering::Relaxed) {
            if active.smoke_mode {
                "Smoke Draining".into()
            } else {
                "Draining".into()
            }
        } else if active.smoke_mode {
            "Smoke Test".into()
        } else if stage == STAGE_WARMUP || elapsed < active.warmup_secs {
            "Warmup".into()
        } else {
            "Running".into()
        };

        let waiting_for = if !running {
            String::new()
        } else if stage == STAGE_CONNECTING {
            "Connecting Initiator FIX session and waiting for Logon…".into()
        } else if stage == STAGE_WAITING_BROKER {
            let pending: Vec<String> = sessions
                .iter()
                .filter(|s| !s.active)
                .map(|s| format!("{} ({})", s.name, s.state))
                .collect();
            if pending.is_empty() {
                "Waiting for Fast-Broker Acceptor FIX session to reach Active…".into()
            } else {
                format!("Waiting for FIX Logon: {}", pending.join(", "))
            }
        } else if stage == STAGE_DRAINING || active.stop.load(Ordering::Relaxed) {
            let expected_at_broker = orders_sent.saturating_sub(rejected);
            let awaiting_broker = if active.broker_expected {
                expected_at_broker.saturating_sub(broker_received)
            } else {
                0
            };
            let awaiting_acks = orders_sent.saturating_sub(acked.saturating_add(rejected));
            let idle_info = if active.drain_timeout_secs > 0.0 {
                format!(
                    "draining {:.1}s · idle {:.1}s / {:.0}s timeout",
                    drain_elapsed_secs, idle_secs, active.drain_timeout_secs
                )
            } else {
                format!("draining {drain_elapsed_secs:.1}s")
            };
            if active.dma && awaiting_broker > 0 {
                format!(
                    "Waiting for OMS to forward {awaiting_broker}/{expected_at_broker} order(s) to Broker (Broker rx {broker_received}, Ack {acked}, Full {full_fills}) · {idle_info}"
                )
            } else if awaiting_acks > 0 {
                format!(
                    "Waiting for {awaiting_acks}/{orders_sent} Ack(s) from OMS (Broker rx {broker_received}, Broker tx {broker_sent}, Ack {acked}, Full {full_fills}) · {idle_info}"
                )
            } else if inflight > 0 {
                format!(
                    "Waiting for {inflight} open order(s) to Fill/Close (Ack {acked}/{orders_sent}, Partial {partial_fills}, Full {full_fills}) · {idle_info}"
                )
            } else {
                format!("Finalizing report… ({idle_info})")
            }
        } else if stage == STAGE_WARMUP || (!active.smoke_mode && elapsed < active.warmup_secs) {
            format!(
                "Warmup ({elapsed:.1}s / {:.1}s) · Sent {orders_sent}/{} · Ack {acked} · In-Flight {inflight}",
                active.warmup_secs, active.planned_orders
            )
        } else if active.smoke_mode {
            format!(
                "Sending smoke orders ({orders_sent}/{}) · Broker rx {broker_received} · Ack {acked} · Full {full_fills}",
                active.planned_orders
            )
        } else if active.planned_orders > 0 {
            if active.dma {
                format!(
                    "Sending {orders_sent}/{} · Broker rx {broker_received} · DMA matched Fwd {dma_forward_matched} / Ack {dma_ack_matched} / Fill {dma_fill_matched}",
                    active.planned_orders
                )
            } else {
                format!(
                    "Sending {orders_sent}/{} · Ack {acked} · Full {full_fills} · In-Flight {inflight}",
                    active.planned_orders
                )
            }
        } else {
            format!(
                "Fast-Broker listening · Received {broker_received} · Replies sent {broker_sent}"
            )
        };
        #[allow(clippy::cast_precision_loss)]
        let current_rate = if elapsed > 0.05 {
            orders_sent as f64 / elapsed
        } else {
            0.0
        };

        let (capacity_ladder, capacity) = active.live.ladder.snapshot();
        LoadStatus {
            active_profile_ids: if running {
                active.active_profile_ids.clone()
            } else {
                Vec::new()
            },
            connected_profile_ids,
            sessions,
            running,
            smoke_running: running && active.smoke_mode,
            dma: active.dma,
            phase,
            waiting_for,
            elapsed_secs: elapsed,
            drain_elapsed_secs,
            idle_secs,
            drain_timeout_secs: active.drain_timeout_secs,
            planned_orders: active.planned_orders,
            orders_sent,
            warmup_orders: active.live.warmup_orders.load(Ordering::Relaxed),
            acked,
            partial_fills,
            full_fills,
            replaces_sent: active.live.replaces_sent.load(Ordering::Relaxed),
            cancels_sent: active.live.cancels_sent.load(Ordering::Relaxed),
            rejected,
            inflight,
            broker_received,
            broker_sent,
            dma_forward_matched,
            dma_ack_matched,
            dma_fill_matched,
            current_rate,
            latest_p50_us: active.live.latest_p50_us.load(Ordering::Relaxed),
            latest_p99_us: active.live.latest_p99_us.load(Ordering::Relaxed),
            latest_p99_9_us: active.live.latest_p99_9_us.load(Ordering::Relaxed),
            capacity_ladder,
            capacity,
            latest_report: shared.0,
            latest_smoke: shared.1,
            last_error: shared.2,
        }
    }

    pub fn shutdown(&mut self) {
        self.stop(true);
        if let Some(active) = &mut self.active
            && let Some(h) = active.handle.take()
        {
            let _ = h.join();
        }
        if let Some(mut pool) = self.pool.take() {
            pool.shutdown();
        }
    }
}

impl SharedResult {
    fn clone_values(
        &self,
    ) -> (
        Option<BenchmarkReport>,
        Option<SmokeTestReport>,
        Option<String>,
    ) {
        (
            self.latest_report.clone(),
            self.latest_smoke.clone(),
            self.last_error.clone(),
        )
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
        saved.profile.dialect().require_standard_orders()?;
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
    init_pairs: Vec<(SavedProfile, fix_session::SequenceNumbers, bool)>,
    acc_pairs: Vec<(SavedProfile, fix_session::SequenceNumbers, bool)>,
    live: &Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<BenchmarkReport> {
    let wall_start = Instant::now();
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_readiness = (!init_pairs.is_empty() && !acc_pairs.is_empty()).then(|| {
        let profiles: Vec<SavedProfile> = acc_pairs.iter().map(|(p, _, _)| p.clone()).collect();
        Arc::new(BrokerReadiness::new(&profiles))
    });

    // 1. Spawn all Fast Broker acceptors first and wait until listening.
    let mut broker_handles = Vec::with_capacity(acc_pairs.len());
    let mut broker_ready = Vec::with_capacity(acc_pairs.len());
    for (saved, seq, auto_match) in acc_pairs {
        let (ready, receiver) = std::sync::mpsc::channel();
        broker_ready.push(receiver);
        let run_tag = run.tag.clone();
        let b_cfg = config.broker.clone();
        let batch = config.batching.clone();
        let live_c = Arc::clone(live);
        let readiness_c = broker_readiness.clone();
        let b_stop = if init_pairs.is_empty() {
            Arc::clone(stop)
        } else {
            Arc::clone(&broker_stop)
        };
        let paired_with_initiators = !init_pairs.is_empty();
        let b_abort = Arc::clone(abort);
        let h = thread::Builder::new()
            .name(format!("fix-broker-{}", saved.id))
            .spawn(move || {
                run_broker_worker(
                    &saved,
                    seq,
                    auto_match,
                    &run_tag,
                    b_cfg,
                    &batch,
                    live_c,
                    &ready,
                    readiness_c.as_deref(),
                    paired_with_initiators,
                    &b_stop,
                    &b_abort,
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
    for (saved, seq, auto_match) in init_pairs {
        let run_tag = run.tag.clone();
        let cfg_c = config.clone();
        let live_c = Arc::clone(live);
        let readiness_c = broker_readiness.clone();
        let stop_c = Arc::clone(stop);
        let abort_c = Arc::clone(abort);
        let member = ladder::LadderMember {
            live: Arc::clone(live),
            profile_id: saved.id,
        };
        let h = thread::Builder::new()
            .name(format!("fix-load-{}", saved.id))
            .spawn(move || {
                let _member = member;
                run_initiator_worker(
                    saved,
                    seq,
                    auto_match,
                    &run_tag,
                    cfg_c,
                    false,
                    live_c,
                    readiness_c.as_deref(),
                    &stop_c,
                    &abort_c,
                )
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

    // If pre-flight checks (e.g. broker down / logon failed) aborted before sending any orders,
    // checkpoint sequences and surface the exact error without saving a wasted empty report.
    if !init_outcomes.is_empty()
        && init_outcomes
            .iter()
            .all(|o| o.stats.orders_sent == 0 && o.stats.error.is_some())
    {
        if let Ok(store) = open_store() {
            checkpoint_outcomes(&store, &init_outcomes, &broker_outcomes);
        }
        let msg = init_outcomes
            .iter()
            .find_map(|o| o.stats.error.as_deref())
            .unwrap_or("Load test failed before sending any orders.");
        return Err(invalid(msg));
    }

    finalize_benchmark_report(
        open_store,
        run,
        wall_start.elapsed().as_secs_f64().max(0.001),
        config,
        init_outcomes,
        &broker_outcomes,
        live,
        abort.load(Ordering::Relaxed),
    )
}

fn wait_for_pool_active(
    inits: &[InitDispatch],
    brokers: &[BrokerDispatch],
    stop: &AtomicBool,
    abort: &AtomicBool,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut not_ready = Vec::new();
        for st in inits
            .iter()
            .map(|(_, _, s)| s)
            .chain(brokers.iter().map(|(_, _, s)| s))
        {
            let snap = st
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if !snap.active {
                let err_suffix = snap.error.as_deref().map_or_default(|e| format!(": {e}"));
                not_ready.push(format!(
                    "{} '{}' ({}) is {}{}",
                    snap.role, snap.name, snap.address, snap.state, err_suffix
                ));
            }
        }
        if not_ready.is_empty() {
            return Ok(());
        }
        if stop.load(Ordering::Relaxed)
            || abort.load(Ordering::Relaxed)
            || Instant::now() >= deadline
        {
            return Err(invalid(format!(
                "Cannot run: {} (not Active). Ensure all FIX connections are Active before running. No orders were sent.",
                not_ready.join("; ")
            )));
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_persistent_jobs(
    run_tag: &str,
    config: &LoadConfig,
    smoke_mode: bool,
    inits: &[InitDispatch],
    brokers: &[BrokerDispatch],
    live: &Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<(Vec<InitiatorOutcome>, Vec<BrokerOutcome>)> {
    let broker_stop = Arc::new(AtomicBool::new(false));
    let paired_with_initiators = !inits.is_empty();
    let mut broker_rxs = Vec::with_capacity(brokers.len());
    let mut broker_started_rxs = Vec::with_capacity(brokers.len());
    for (_, tx, _) in brokers {
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let job = BrokerRunJob {
            run_tag: run_tag.to_owned(),
            broker_cfg: config.broker.clone(),
            batching: config.batching.clone(),
            live: Arc::clone(live),
            paired_with_initiators,
            stop: if inits.is_empty() {
                Arc::clone(stop)
            } else {
                Arc::clone(&broker_stop)
            },
            abort: Arc::clone(abort),
            started_tx,
            done_tx,
        };
        tx.send(BrokerCommand::StartRun(job))
            .map_err(|_| invalid("Persistent broker session stopped unexpectedly."))?;
        broker_started_rxs.push(started_rx);
        broker_rxs.push(done_rx);
    }

    // Wait for every persistent broker to enter serve_connection_run BEFORE releasing initiators,
    // preventing smoke/load orders from being dropped in the broker's idle loop.
    let start_deadline = Instant::now() + Duration::from_secs(3);
    for rx in broker_started_rxs {
        let rem = start_deadline.saturating_duration_since(Instant::now());
        if rx.recv_timeout(rem).is_err() {
            broker_stop.store(true, Ordering::Relaxed);
            return Err(invalid(
                "Timed out waiting for persistent broker session to start run.",
            ));
        }
    }

    let mut init_rxs = Vec::with_capacity(inits.len());
    for (_, tx, _) in inits {
        let (done_tx, done_rx) = mpsc::channel();
        let job = InitiatorRunJob {
            run_tag: run_tag.to_owned(),
            config: config.clone(),
            smoke_mode,
            live: Arc::clone(live),
            stop: Arc::clone(stop),
            abort: Arc::clone(abort),
            done_tx,
        };
        tx.send(InitiatorCommand::StartRun(job))
            .map_err(|_| invalid("Persistent initiator session stopped unexpectedly."))?;
        init_rxs.push(done_rx);
    }

    let mut init_outcomes = Vec::with_capacity(init_rxs.len());
    for rx in init_rxs {
        if let Ok(outcome) = rx.recv() {
            init_outcomes.push(outcome);
        }
    }

    broker_stop.store(true, Ordering::Relaxed);
    let mut broker_outcomes = Vec::with_capacity(broker_rxs.len());
    for rx in broker_rxs {
        if let Ok(outcome) = rx.recv() {
            broker_outcomes.push(outcome);
        }
    }

    Ok((init_outcomes, broker_outcomes))
}

#[allow(clippy::too_many_arguments)]
fn execute_persistent_run(
    open_store: impl FnOnce() -> Result<Store>,
    run: &RunIdentity,
    config: &LoadConfig,
    inits: &[InitDispatch],
    brokers: &[BrokerDispatch],
    live: &Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<BenchmarkReport> {
    live.stage.store(STAGE_WAITING_BROKER, Ordering::Relaxed);
    wait_for_pool_active(inits, brokers, stop, abort, Duration::from_secs(15))?;
    if inits.is_empty() {
        live.stage.store(STAGE_SENDING, Ordering::Relaxed);
    }
    let wall_start = Instant::now();
    let (init_outcomes, broker_outcomes) =
        dispatch_persistent_jobs(&run.tag, config, false, inits, brokers, live, stop, abort)?;
    finalize_benchmark_report(
        open_store,
        run,
        wall_start.elapsed().as_secs_f64().max(0.001),
        config,
        init_outcomes,
        &broker_outcomes,
        live,
        abort.load(Ordering::Relaxed),
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn execute_persistent_smoke_run(
    open_store: impl FnOnce() -> Result<Store>,
    run: &RunIdentity,
    config: &LoadConfig,
    inits: &[InitDispatch],
    brokers: &[BrokerDispatch],
    live: &Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<SmokeTestReport> {
    live.stage.store(STAGE_WAITING_BROKER, Ordering::Relaxed);
    wait_for_pool_active(inits, brokers, stop, abort, Duration::from_secs(15))?;
    if inits.is_empty() {
        live.stage.store(STAGE_SENDING, Ordering::Relaxed);
    }
    let wall_start = Instant::now();
    let (init_outcomes, broker_outcomes) =
        dispatch_persistent_jobs(&run.tag, config, true, inits, brokers, live, stop, abort)?;
    let duration_secs = wall_start.elapsed().as_secs_f64().max(0.001);
    let completion_secs = init_outcomes
        .iter()
        .filter_map(|o| o.first_sent_at)
        .min()
        .zip(
            init_outcomes
                .iter()
                .filter_map(|o| o.last_response_at)
                .max(),
        )
        .map(|(start, end)| end.saturating_duration_since(start).as_secs_f64());

    if let Ok(store) = open_store() {
        checkpoint_outcomes(&store, &init_outcomes, &broker_outcomes);
    }

    let mut orders = Vec::new();
    let mut sessions = Vec::with_capacity(init_outcomes.len() + broker_outcomes.len());
    let mut orders_sent = 0u64;
    let mut acked = 0u64;
    let mut filled = 0u64;
    let mut rejected = 0u64;
    let mut open_orders = 0u64;

    let (dma_matched, dma_submitted, dma_diagnostics, dma_per_order) = if let Some(dma) = &live.dma
    {
        let tracker = dma
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let report = tracker.report();
        let mut per = std::collections::HashMap::new();
        for init in &init_outcomes {
            for trace in &init.smoke_traces {
                if let Some(s) = tracker.order_summary(&trace.cl_ord_id) {
                    per.insert(trace.cl_ord_id.clone(), s.clone());
                }
            }
        }
        (
            report.matched,
            report.submitted,
            Some(report.diagnostics),
            per,
        )
    } else {
        (0, 0, None, std::collections::HashMap::new())
    };

    for init in &init_outcomes {
        orders_sent += init.stats.orders_sent;
        acked += init.stats.acks;
        filled += init.stats.full_fills;
        rejected += init.stats.rejects;
        open_orders += init.stats.unacked;
        sessions.push(init.stats.clone());
        for trace in &init.smoke_traces {
            let status = if trace.rejected {
                "Rejected"
            } else if trace.full_filled {
                "Filled"
            } else if trace.partial_fills > 0 {
                "Partial"
            } else if trace.ack_us.is_some() {
                "Acked"
            } else {
                "Open"
            };
            let dma_info = dma_per_order.get(&trace.cl_ord_id);
            orders.push(SmokeOrderResult {
                profile_id: init.stats.profile_id,
                session_name: init.stats.name.clone(),
                symbol: trace.symbol.clone(),
                cl_ord_id: trace.cl_ord_id.clone(),
                side: trace.side.clone(),
                qty: trace.qty,
                price: trace.price.clone(),
                status: status.into(),
                ack_us: trace.ack_us,
                fill_us: trace.fill_us,
                dma_forward_us: dma_info.and_then(|d| d.forward_us),
                dma_ack_return_us: dma_info.and_then(|d| d.ack_return_us),
                dma_fill_return_us: dma_info.and_then(|d| d.fill_return_us),
                dma_matched: dma_info.is_some_and(|d| d.matched),
                dma_translated: dma_info.is_some_and(|d| d.translated),
                broker_cl_ord_id: dma_info.and_then(|d| d.broker_cl_ord_id.clone()),
                reject_reason: trace.reject_reason.clone(),
            });
        }
    }
    for brk in &broker_outcomes {
        sessions.push(brk.stats.clone());
    }

    let session_err = sessions.iter().find_map(|s| s.error.clone());
    let has_gaps_or_disc = sessions.iter().any(|s| s.seq_gaps > 0 || s.disconnects > 0);
    let dma_incomplete = dma_diagnostics
        .as_ref()
        .is_some_and(DmaDiagnostics::has_errors);

    let (passed, summary) = if let Some(err) = session_err {
        (false, format!("Session error: {err}"))
    } else if orders_sent == 0 {
        (false, "No smoke test orders were sent.".into())
    } else if has_gaps_or_disc {
        (
            false,
            "Session sequence gaps or disconnects occurred during smoke test.".into(),
        )
    } else if rejected > 0 {
        (
            false,
            format!("{rejected} of {orders_sent} smoke test orders were rejected."),
        )
    } else if config.dma && (dma_incomplete || dma_submitted == 0) {
        let diag = dma_diagnostics
            .as_ref()
            .map_or_default(DmaDiagnostics::summary);
        (false, format!("DMA correlation incomplete. {diag}"))
    } else if acked == 0 && filled == 0 {
        (
            false,
            format!(
                "0 of {orders_sent} smoke orders received execution reports (check peer/OMS routing)."
            ),
        )
    } else if acked < orders_sent && filled < orders_sent {
        (
            false,
            format!(
                "Only {acked}/{orders_sent} orders acknowledged and {filled}/{orders_sent} filled."
            ),
        )
    } else if config.dma {
        let translated_note = if dma_diagnostics
            .as_ref()
            .is_some_and(DmaDiagnostics::has_translations)
        {
            " (OMS ID-translated)"
        } else {
            ""
        };
        (
            true,
            format!(
                "{orders_sent}/{orders_sent} symbols passed · {acked} acked, {filled} filled · DMA {dma_matched}/{dma_submitted} matched{translated_note}"
            ),
        )
    } else {
        (
            true,
            format!("{orders_sent}/{orders_sent} symbols passed · {acked} acked, {filled} filled"),
        )
    };

    Ok(SmokeTestReport {
        started_ms: run.started_ms,
        duration_secs,
        completion_secs,
        passed,
        summary,
        dma: config.dma,
        orders_sent,
        acked,
        filled,
        rejected,
        open_orders,
        dma_matched,
        dma_submitted,
        dma_diagnostics,
        orders,
        sessions,
    })
}

fn checkpoint_outcomes(
    store: &Store,
    init_outcomes: &[InitiatorOutcome],
    broker_outcomes: &[BrokerOutcome],
) {
    for o in init_outcomes {
        let _ = store.set_sequences(
            o.stats.profile_id,
            o.final_seq.next_sender,
            o.final_seq.next_target,
        );
    }
    for o in broker_outcomes {
        let _ = store.set_sequences(
            o.stats.profile_id,
            o.final_seq.next_sender,
            o.final_seq.next_target,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_benchmark_report(
    open_store: impl FnOnce() -> Result<Store>,
    run: &RunIdentity,
    duration_secs: f64,
    config: &LoadConfig,
    init_outcomes: Vec<InitiatorOutcome>,
    broker_outcomes: &[BrokerOutcome],
    live: &Arc<LiveCounters>,
    aborted: bool,
) -> Result<BenchmarkReport> {
    let mut dma_intervals_ns = Some(BTreeMap::new());
    let mut dma_us = None;
    let timing = live.dma.as_ref().map(|dma| {
        let mut tracker = dma
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut timing = tracker.report();
        if let Some(init) = init_outcomes.first() {
            timing.open_acked = init.open_acked;
            timing.awaiting_ack = init.stats.unacked.saturating_sub(init.open_acked);
            timing.injection_secs = init.injection_secs;
        }
        dma_us = Some(tracker.measurements());
        dma_intervals_ns = tracker.take_intervals();
        timing
    });
    let mut report = assemble_report(
        run,
        duration_secs,
        config,
        &init_outcomes,
        broker_outcomes,
        timing,
        aborted,
    )?;

    let complete =
        dma_intervals_ns.is_some() && init_outcomes.iter().all(|o| o.intervals_ns.is_some());
    if complete {
        report.series_origin_ms = live.origin.get().map(|(_, ms)| *ms);
    } else {
        report.measurement_version = Some(1);
        report.warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Info,
            code: "interval_archive_unavailable".into(),
            title: "Interval histograms unavailable".into(),
            detail: "The interval recorder reached its memory or processing limit. The run summary and whole-run measurements are available.".into(),
        });
    }
    // Checkpoint final sequence numbers & persist benchmark report in SQLite.
    let store = open_store()?;
    checkpoint_outcomes(&store, &init_outcomes, broker_outcomes);
    let measurements = measurements::Measurements {
        version: if complete { measurements::VERSION } else { 1 },
        dma_intervals_ns: if complete {
            dma_intervals_ns.unwrap_or_default()
        } else {
            BTreeMap::new()
        },
        run_id: report.id.clone(),
        initiators: init_outcomes
            .into_iter()
            .map(|mut o| {
                if !complete {
                    o.intervals_ns = None;
                }
                o.into()
            })
            .collect(),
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
    aborted: bool,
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
                        acc.absorb(s);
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

    if inits.len() > 1 && inits.iter().all(|o| o.intervals_ns.is_some()) {
        interval::pool_acks(inits, series_map.values_mut())?;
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

    if let Some(dma) = &dma {
        for step in &mut step_summaries {
            step.dma = Some(dma.step_p99(step.step_index));
        }
    }
    let capacity = capacity::evaluate(
        &config.sla,
        &mut step_summaries,
        config.injection == InjectionMode::OpenLoop,
    );
    let target_rate = planned_target_rate(config, inits.len());
    let (sla_passed, sla_checks) = evaluate_sla(
        config,
        &SlaInputs {
            target_rate,
            sustained_rate: sustained_orders_per_sec,
            funnel: &funnel,
            ack_service: &ack_service,
            dma: dma.as_ref(),
            steps: &step_summaries,
        },
    );
    let mut warnings = detect_warnings(
        config,
        &funnel,
        &ack_service,
        &ack_corrected,
        &sessions,
        &time_series,
    );
    // A DMA correlation error fails the run through `failed`, so its warnings do not count here.
    let warned = !warnings.is_empty();
    if let Some(dma) = &dma {
        dma_warnings(&dma.diagnostics, &mut warnings);
    }
    let failed = sessions.iter().any(|s| s.error.is_some())
        || dma.as_ref().is_some_and(|d| d.diagnostics.has_errors());
    let status = run_status(aborted, failed, sla_passed, warned).into();

    let completion_secs = if inits.is_empty() {
        brokers
            .iter()
            .filter_map(|o| o.first_order_at)
            .min()
            .zip(brokers.iter().filter_map(|o| o.last_reply_at).max())
            .map(|(start, end)| end.saturating_duration_since(start).as_secs_f64())
    } else {
        inits
            .iter()
            .filter_map(|o| o.first_sent_at)
            .min()
            .zip(inits.iter().filter_map(|o| o.last_response_at).max())
            .map(|(start, end)| end.saturating_duration_since(start).as_secs_f64())
    };

    Ok(BenchmarkReport {
        series_origin_ms: None,
        series_secs: inits.iter().map(|o| o.series_secs).fold(0.0, f64::max),
        measurement_version: Some(measurements::VERSION),
        id: run.report_id(),
        name: if config.name.trim().is_empty() {
            "Load Benchmark".into()
        } else {
            config.name.clone()
        },
        started_ms: run.started_ms,
        duration_secs,
        completion_secs,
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
        capacity,
        sessions,
        reject_reasons,
        warnings,
        dma,
    })
}

fn dma_warnings(diagnostics: &DmaDiagnostics, warnings: &mut Vec<BenchmarkWarning>) {
    if diagnostics.has_translations() {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Info,
            code: "dma_id_translated".into(),
            title: "OMS translated FIX IDs (ClOrdID / ExecID)".into(),
            detail: format!(
                "Correlated {} street order(s) and {} execution report(s) using OMS secondary tags / order attributes because the OMS rewrote ClOrdID (11) or ExecID (17).",
                diagnostics.translated_order_matches, diagnostics.translated_response_matches
            ),
        });
    }
    if diagnostics.has_errors() {
        warnings.push(BenchmarkWarning {
            severity: WarningSeverity::Critical,
            code: "dma_correlation".into(),
            title: "DMA correlation is incomplete".into(),
            detail: format!(
                "{} Only matched events contribute to DMA latency.",
                diagnostics.summary()
            ),
        });
    }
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
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_fast_logout_cannot_strand_a_late_initiator_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("startup.db")).unwrap();
        let a = store.create_loopback_pair().unwrap().acceptor_id;
        let b = store.create_loopback_pair().unwrap().acceptor_id;
        let brokers: Vec<_> = store
            .profiles()
            .unwrap()
            .into_iter()
            .filter(|p| p.id == a || p.id == b)
            .collect();
        let start = BrokerReadiness::new(&brokers);
        start.set_active(a, true);
        start.set_active(a, false);
        start.set_active(b, true);
        assert!(
            !start.startup_complete(),
            "the brokers were never active together"
        );
        start.set_active(a, true);
        assert!(start.startup_complete());
        // One initiator completes its burst before the other polls again.
        start.set_active(a, false);
        assert!(
            start.startup_complete(),
            "the second initiator missed the start"
        );
    }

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
            false,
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
    fn version_one_measurements_keep_raw_and_advanced_exports() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("archive.db")).unwrap();
        let mut old = assemble_report(
            &RunIdentity::new(1, 1),
            1.0,
            &LoadConfig::default(),
            &[verdict_outcome(true, Steps::None)],
            &[],
            None,
            false,
        )
        .unwrap();
        old.measurement_version = Some(1);
        let old_data = serde_json::json!({
            "run_id": old.id, "version": 1, "dma_us": null,
            "initiators": [{
                "profile_id":0, "warmup_orders":0, "steady_secs":1.0,
                "replaces_acked":0, "cancels_acked":0,"reject_reasons":{},
                "time_series":[], "steps":[],"step_ack_us":[], "latency_us":null
            }]
        });
        store
            .save_benchmark(
                &old.id,
                &serde_json::to_string(&old).unwrap(),
                &old_data.to_string(),
            )
            .unwrap();
        let (_, _, raw) = report::export_report(&store, &old.id, "raw").unwrap();
        let archive: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(archive["measurements"], old_data);
        let (_, _, html) = report::export_report(&store, &old.id, "advanced").unwrap();
        let page = String::from_utf8(html).unwrap();
        assert!(page.contains("Advanced benchmark report"));
        assert!(!page.contains("benchmark-charts"));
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
        let (_, _, raw) = report::export_report(&store, &report.id, "raw").unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let data = &saved["measurements"];
        assert_eq!(data["version"], 2);
        let series = &data["initiators"][0]["intervals_ns"]["ack_service"];
        for point in &report.time_series {
            let bins = &series[point.second.to_string()];
            let count = bins
                .as_array()
                .into_iter()
                .flatten()
                .map(|bin| bin[1].as_u64().unwrap())
                .sum::<u64>();
            assert_eq!(count, point.timed_acks);
        }
        assert_eq!(
            report.time_series.iter().map(|p| p.timed_acks).sum::<u64>(),
            report.ack_service.count
        );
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
                drain_secs: 0.0,
                stop_at_first_fail: false,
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
        // Step 2 sent nothing, so it misses the default 90% rate limit and caps capacity at step 1.
        let first = &report.capacity_ladder[0];
        assert_eq!(first.orders_sent, 1);
        assert!(first.p50_us > 0 && first.p99_us >= first.p50_us && first.p99_9_us >= first.p99_us);
        let verdicts: Vec<_> = report.capacity_ladder.iter().map(|s| s.verdict).collect();
        assert_eq!(
            verdicts,
            [
                Some(capacity::StepVerdict::Pass),
                Some(capacity::StepVerdict::Fail)
            ]
        );
        let cap = report.capacity.as_ref().unwrap();
        assert_eq!((cap.max_rate_per_sec, cap.limit_found), (Some(5), true));
        let html = report::render_html_report(&report);
        assert!(html.contains("<h2>Capacity Ladder</h2>"));
        assert!(html.contains("Max sustained rate: 5 ord/s (Ack p99 ≤ 25.00 ms). Step 2 (10 ord/s) failed: Ack p99 has no samples; Rate 0.0% of target &lt; 90.0%."));
        let csv = report::render_csv_report(&report);
        assert!(csv.contains("\n# Capacity Ladder\n# Max sustained rate: 5 ord/s"));
        assert!(
            csv.contains(
                "\n2,10,0.0,0,0,0,,,,,0,0,0,0,,,FAIL,Ack p99 has no samples; Rate 0.0% of target < 90.0%\n"
            ),
            "{csv}"
        );
    }

    fn drained_ladder(
        store: &Store,
        start_rate: u64,
        drain_secs: f64,
        stop_at_first_fail: bool,
        sla: SlaTargets,
        broker: FastBrokerConfig,
    ) -> LoadConfig {
        let pair = store.create_loopback_pair().unwrap();
        LoadConfig {
            initiator_profile_ids: vec![pair.initiator_id],
            acceptor_profile_ids: vec![pair.acceptor_id],
            schedule: ScheduleKind::StepLadder {
                start_rate,
                end_rate: start_rate * 3,
                step_rate: start_rate,
                step_secs: 0.3,
                drain_secs,
                stop_at_first_fail,
            },
            broker,
            sla,
            warmup_secs: 0.0,
            drain_timeout_secs: 0.1,
            ..LoadConfig::default()
        }
    }

    /// Runs to the end and returns the report and the live rows seen while the run was active.
    fn run_ladder(store: &Store, config: LoadConfig) -> (BenchmarkReport, Vec<StepSummary>) {
        let mut coord = LoadCoordinator::default();
        coord.start(store, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut live = Vec::new();
        loop {
            let status = coord.status();
            if !status.running {
                return (status.latest_report.unwrap(), live);
            }
            if status.capacity_ladder.len() > live.len() {
                live = status.capacity_ladder;
            }
            assert!(Instant::now() < deadline, "ladder did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn no_fills() -> FastBrokerConfig {
        FastBrokerConfig {
            partial_fills: 0,
            full_fill_remainder: false,
            ..FastBrokerConfig::default()
        }
    }

    #[test]
    fn stop_at_first_fail_needs_a_drain_and_the_drain_has_a_range() {
        let config = |drain_secs: f64, stop_at_first_fail: bool| LoadConfig {
            initiator_profile_ids: vec![1],
            schedule: ScheduleKind::StepLadder {
                start_rate: 10,
                end_rate: 20,
                step_rate: 10,
                step_secs: 1.0,
                drain_secs,
                stop_at_first_fail,
            },
            ..LoadConfig::default()
        };
        assert!(config(5.0, true).validate().is_ok());
        assert!(config(0.0, false).validate().is_ok());
        assert!(config(3_600.0, false).validate().is_ok());
        assert!(config(0.0, true).validate().is_err());
        assert_eq!(
            config(0.0, false).schedule.label(),
            "Ladder 10→20/s (+10 every 1s)"
        );
        assert_eq!(
            config(5.0, true).schedule.label(),
            "Ladder 10→20/s (+10 every 1s, drain ≤ 5s)"
        );
        for bad in [-1.0, 3_600.5, f64::NAN] {
            assert!(config(bad, false).validate().is_err(), "{bad}");
        }
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn drained_ladder_judges_each_step_live_and_keeps_drain_time_out_of_the_step_rate() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drain.sqlite3")).unwrap();
        let sla = SlaTargets {
            max_p99_ack_us: Some(200_000),
            min_sustained_rate_pct: Some(90.0),
            ..SlaTargets::default()
        };
        let config = drained_ladder(&store, 20, 2.0, false, sla, no_fills());
        let (report, live) = run_ladder(&store, config);
        assert_eq!(report.capacity_ladder.len(), 3);
        for step in &report.capacity_ladder {
            let drain = step.drain.as_ref().unwrap();
            assert_eq!(
                drain.open_orders, 0,
                "step {} did not drain",
                step.step_index
            );
            assert!(drain.secs < 2.0);
            // 6, 12, 18 orders in a 0.3 s window: the drain wait after the window does not count.
            assert!((step.achieved_rate - step.target_rate as f64).abs() < 0.01);
            assert_eq!(step.verdict, Some(capacity::StepVerdict::Pass));
        }
        assert_eq!(report.capacity.unwrap().max_rate_per_sec, Some(60));
        // Rows 1 and 2 were judged while later steps still ran.
        assert!(live.len() >= 2, "live rows: {}", live.len());
        assert_eq!(live[0].verdict, Some(capacity::StepVerdict::Pass));
        assert_eq!(live[0].orders_sent, 6);
    }

    #[test]
    fn drained_ladder_joins_every_initiator_at_each_step() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("join.sqlite3")).unwrap();
        let mut config = drained_ladder(&store, 20, 2.0, false, SlaTargets::default(), no_fills());
        let second = store.create_loopback_pair().unwrap();
        config.initiator_profile_ids.push(second.initiator_id);
        config.acceptor_profile_ids.push(second.acceptor_id);
        let (report, live) = run_ladder(&store, config);
        let sent: Vec<u64> = report
            .capacity_ladder
            .iter()
            .map(|s| s.orders_sent)
            .collect();
        assert_eq!(sent, [12, 24, 36]);
        assert!(!live.is_empty());
        assert_eq!((live[0].target_rate, live[0].orders_sent), (40, 12));
    }

    #[test]
    fn stop_at_first_fail_ends_the_run_after_the_first_failing_step() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("stop.sqlite3")).unwrap();
        let sla = SlaTargets {
            max_p99_ack_us: Some(1),
            ..SlaTargets::default()
        };
        let config = drained_ladder(&store, 20, 2.0, true, sla, no_fills());
        let (report, _) = run_ladder(&store, config);
        assert_eq!(report.capacity_ladder.len(), 1);
        assert_eq!(report.funnel.orders_sent, 6);
        assert_eq!(
            report.capacity_ladder[0].verdict,
            Some(capacity::StepVerdict::Fail)
        );
        let cap = report.capacity.unwrap();
        assert_eq!((cap.max_rate_per_sec, cap.limit_found), (None, true));
    }

    #[test]
    fn a_step_whose_orders_get_no_reply_fails_at_the_drain_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("silent.sqlite3")).unwrap();
        let silent = FastBrokerConfig {
            auto_ack: false,
            ..no_fills()
        };
        let config = drained_ladder(&store, 20, 0.3, false, SlaTargets::default(), silent);
        let (report, _) = run_ladder(&store, config);
        // Without Stop at First Failing Step the run goes on. Each step counts only its own open orders.
        let open: Vec<u64> = report
            .capacity_ladder
            .iter()
            .map(|s| s.drain.as_ref().unwrap().open_orders)
            .collect();
        assert_eq!(open, [6, 12, 18]);
        let step = &report.capacity_ladder[0];
        assert_eq!(step.failures, vec!["6 orders did not drain in 0.3 s"]);
        assert_eq!(step.verdict, Some(capacity::StepVerdict::Fail));
    }

    #[test]
    fn a_step_drains_when_the_oms_rejects_every_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("reject.sqlite3")).unwrap();
        let reject = FastBrokerConfig {
            reject_pct: 100,
            ..no_fills()
        };
        let config = drained_ladder(&store, 20, 2.0, false, SlaTargets::default(), reject);
        let (report, _) = run_ladder(&store, config);
        assert_eq!(report.funnel.rejected, 36);
        for step in &report.capacity_ladder {
            let drain = step.drain.as_ref().unwrap();
            assert_eq!(drain.open_orders, 0);
            assert!(drain.secs < 2.0, "{}", drain.secs);
        }
    }

    #[test]
    fn dma_ladder_drains_each_step_when_every_hop_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("dma.sqlite3")).unwrap();
        let mut config = drained_ladder(&store, 20, 2.0, false, SlaTargets::default(), no_fills());
        config.dma = true;
        let (report, live) = run_ladder(&store, config);
        assert_eq!(report.capacity_ladder.len(), 3);
        for step in &report.capacity_ladder {
            let drain = step.drain.as_ref().unwrap();
            assert_eq!(drain.open_orders, 0);
            // The DMA check runs at once and then every 10 ms, not only at the drain limit.
            assert!(
                drain.secs < 1.0,
                "step {} drained in {}",
                step.step_index,
                drain.secs
            );
            assert!(step.dma.as_ref().unwrap().forward_p99_us.is_some());
        }
        assert!(live[0].dma.as_ref().unwrap().forward_p99_us.is_some());
    }

    #[test]
    fn kept_sessions_run_the_drained_ladder_through_the_same_gate() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("kept.sqlite3")).unwrap();
        let mut config = drained_ladder(&store, 20, 2.0, false, SlaTargets::default(), no_fills());
        config.keep_connected = true;
        let (report, live) = run_ladder(&store, config);
        assert_eq!(report.capacity_ladder.len(), 3);
        assert_eq!(live[0].verdict, Some(capacity::StepVerdict::Pass));
    }

    #[test]
    fn ladder_steps_from_each_initiator_are_summed_before_the_verdict() {
        let outcome = |rate: u64, slips: u64, drift_us: u64, backpressure: u64| InitiatorOutcome {
            stats: SessionStats::default(),
            final_seq: fix_session::SequenceNumbers::default(),
            histograms: None,
            time_series: Vec::new(),
            intervals_ns: Some(BTreeMap::new()),
            series_secs: 1.0,
            step_summaries: vec![
                StepSummary {
                    step_index: 1,
                    target_rate: rate,
                    #[allow(clippy::cast_precision_loss)]
                    achieved_rate: rate as f64,
                    orders_sent: rate,
                    p99_us: 100,
                    pacing_slips: slips,
                    max_pacing_drift_us: drift_us,
                    backpressure_events: backpressure,
                    ..StepSummary::default()
                },
                StepSummary {
                    step_index: 2,
                    target_rate: rate * 2,
                    achieved_rate: 0.0,
                    ..StepSummary::default()
                },
            ],
            step_ack_us: Vec::new(),
            reject_reasons: BTreeMap::new(),
            warmup_orders: 0,
            replaces_acked: 0,
            cancels_acked: 0,
            steady_secs: 1.0,
            injection_secs: 1.0,
            first_sent_at: None,
            last_response_at: None,
            open_acked: 0,
            smoke_traces: Vec::new(),
        };
        let report = assemble_report(
            &RunIdentity::new(1, 1),
            1.0,
            &LoadConfig::default(),
            &[outcome(100, 3, 9_000, 0), outcome(150, 1, 2_000, 4)],
            &[],
            None,
            false,
        )
        .unwrap();
        let step = &report.capacity_ladder[0];
        assert_eq!((step.target_rate, step.orders_sent), (250, 250));
        assert_eq!(
            (
                step.pacing_slips,
                step.max_pacing_drift_us,
                step.backpressure_events
            ),
            (4, 9_000, 4)
        );
        assert_eq!(step.verdict, Some(capacity::StepVerdict::Pass));
        assert_eq!(report.capacity.unwrap().max_rate_per_sec, Some(250));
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
                    dictionary: None,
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
                    dictionary: None,
                },
            )
            .unwrap();

        let cfg = LoadConfig {
            name: "Loopback 500-order Turbo Test".into(),
            dma: false,
            dma_pending_new: false,
            keep_connected: false,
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
                drain_secs: 0.0,
                stop_at_first_fail: false,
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
        let config = LoadConfig {
            dma: true,
            initiator_profile_ids: vec![1],
            sla,
            ..LoadConfig::default()
        };
        let (pass, checks) = evaluate_sla(
            &config,
            &SlaInputs {
                target_rate: None,
                sustained_rate: 0.0,
                funnel: &OrderFunnel::default(),
                ack_service: &dma.ack_return,
                dma: Some(&dma),
                steps: &[],
            },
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
                dictionary: None,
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
            assert_dma_chart_counts(&store, &rep.id);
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

    fn assert_dma_chart_counts(store: &Store, id: &str) {
        let (_, _, chart) = report::export_report(store, id, "charts").unwrap();
        let chart: serde_json::Value = serde_json::from_slice(&chart).unwrap();
        for (key, expected) in [
            ("ack_return", 30),
            ("combined_ack", 30),
            ("fill_return", 90),
            ("partial_fill_return", 60),
            ("full_fill_return", 30),
            ("broker_ack", 30),
        ] {
            let n = chart["dma"][key]
                .as_object()
                .unwrap()
                .values()
                .flat_map(|bins| bins.as_array().unwrap())
                .map(|bin| bin[1].as_u64().unwrap())
                .sum::<u64>();
            assert_eq!(n, expected, "{key}");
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
                    dictionary: None,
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
                    dictionary: None,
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
            dictionary: None,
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
                let mut receiver = wire::Receiver::new(Version::Fix44);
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
                    dictionary: None,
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
                    dictionary: None,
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
            dictionary: None,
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
            let mut receiver = wire::Receiver::new(Version::Fix44);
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

    #[test]
    fn smoke_test_sends_one_order_per_unique_symbol_and_verifies_dma() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("smoke_dma.sqlite3")).unwrap();
        let pair = store.create_loopback_pair().unwrap();
        let mut config = LoadConfig {
            dma: true,
            initiator_profile_ids: vec![pair.initiator_id],
            acceptor_profile_ids: vec![pair.acceptor_id],
            orders: OrderMixConfig {
                symbols: "AAPL, MSFT, NVDA, AAPL".into(),
                random_symbols: true,
                account: "ACCT-SMOKE".into(),
                customer: "CUST-SMOKE".into(),
                replace_pct: 25,
                cancel_pct: 10,
                ..OrderMixConfig::default()
            },
            ..LoadConfig::default()
        };
        config.broker.partial_fills = 1;
        config.broker.full_fill_remainder = true;

        let mut coord = LoadCoordinator::default();
        coord.start_smoke_test(&store, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "smoke test timed out");
            thread::sleep(Duration::from_millis(10));
        }
        let st = coord.status();
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
        let smoke = st.latest_smoke.expect("expected SmokeTestReport");
        assert!(smoke.passed, "smoke failed: {}", smoke.summary);
        assert_eq!(smoke.orders_sent, 3);
        assert_eq!(smoke.acked, 3);
        assert_eq!(smoke.filled, 3);
        assert_eq!(smoke.rejected, 0);
        assert_eq!(
            smoke
                .orders
                .iter()
                .map(|o| o.symbol.as_str())
                .collect::<Vec<_>>(),
            vec!["AAPL", "MSFT", "NVDA"]
        );
        assert!(smoke.orders.iter().all(|o| o.status == "Filled"
            && o.ack_us.is_some()
            && o.dma_matched
            && o.dma_forward_us.is_some()
            && o.dma_ack_return_us.is_some()
            && o.dma_fill_return_us.is_some()));
        // Smoke test keeps sessions connected and Active for immediate follow-up benchmarks.
        assert_eq!(st.connected_profile_ids.len(), 2);
        assert!(st.sessions.iter().all(|s| s.active));
        // Smoke test does not pollute benchmark run history.
        assert!(report::list_reports(&store).unwrap().is_empty());
        coord.disconnect_sessions();
    }

    #[test]
    fn persistent_sessions_run_repeated_benchmarks_without_reconnect_or_clean_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("persistent_runs.sqlite3")).unwrap();
        let pair = store.create_loopback_pair().unwrap();
        let mut coord = LoadCoordinator::default();
        coord
            .connect_sessions(&store, &[pair.initiator_id], &[pair.acceptor_id])
            .unwrap();
        let wait_active = Instant::now() + Duration::from_secs(5);
        while !coord.status().sessions.iter().all(|s| s.active) {
            assert!(Instant::now() < wait_active);
            thread::sleep(Duration::from_millis(10));
        }

        let mut prev_tx = 0u64;
        for (idx, count) in [(0, 25u64), (1, 35u64), (2, 20u64)] {
            let cfg = LoadConfig {
                name: format!("Persistent Run {idx}"),
                initiator_profile_ids: vec![pair.initiator_id],
                acceptor_profile_ids: vec![pair.acceptor_id],
                schedule: ScheduleKind::MaxBurst { count },
                warmup_secs: 0.0,
                drain_timeout_secs: 3.0,
                batching: BatchingConfig {
                    batch_size: 8,
                    busy_poll: false,
                    ..BatchingConfig::default()
                },
                sla: SlaTargets::default(),
                ..LoadConfig::default()
            };
            coord.start(&store, cfg).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord.is_running() {
                assert!(Instant::now() < deadline, "run {idx} timed out");
                thread::sleep(Duration::from_millis(10));
            }
            let st = coord.status();
            assert!(st.last_error.is_none(), "run {idx}: {:?}", st.last_error);
            let rep = st.latest_report.expect("expected report");
            assert_eq!(rep.funnel.orders_sent, count, "run {idx}");
            assert_eq!(rep.funnel.acked, count, "run {idx}");
            assert_eq!(rep.funnel.full_fills, count, "run {idx}");
            assert_eq!(rep.funnel.rejected, 0, "run {idx}");
            assert_eq!(rep.funnel.unacked_or_orphan, 0, "run {idx}");
            assert!(
                rep.sessions
                    .iter()
                    .all(|s| s.disconnects == 0 && s.seq_gaps == 0)
            );
            // Sessions stay connected and Active with monotonically advancing sequence numbers.
            assert!(st.sessions.iter().all(|s| s.active));
            let init_seq = st
                .sessions
                .iter()
                .find(|s| s.profile_id == pair.initiator_id)
                .unwrap()
                .next_sender;
            assert!(init_seq > prev_tx, "expected seq to advance across runs");
            prev_tx = init_seq;
        }
        assert_eq!(report::list_reports(&store).unwrap().len(), 3);
        coord.disconnect_sessions();
        assert_eq!(coord.status().connected_profile_ids, Vec::<i64>::new());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dead_broker_connection_blocks_test_before_sending_any_orders() {
        let oms_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let oms_addr = oms_listener.local_addr().unwrap();
        let broker_addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let orders_at_oms = Arc::new(AtomicUsize::new(0));
        let stop_oms = Arc::new(AtomicBool::new(false));
        let orders_at_oms_c = Arc::clone(&orders_at_oms);
        let stop_oms_c = Arc::clone(&stop_oms);

        // Mock OMS inbound session that accepts the initiator Logon, but has NO outbound broker connection.
        let oms_thread = thread::spawn(move || {
            let oms_profile = Profile {
                name: "MockOMS".into(),
                version: Version::Fix44,
                sender: "OMS_IN".into(),
                target: "CLI_IN".into(),
                role: Role::Acceptor,
                address: oms_addr,
                heartbeat: 30,
                dictionary: None,
            };
            oms_listener.set_nonblocking(true).unwrap();
            let mut seq = fix_session::SequenceNumbers::default();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stop_oms_c.load(Ordering::Relaxed) && Instant::now() < deadline {
                if let Ok((std_stream, _)) = oms_listener.accept() {
                    std_stream.set_nonblocking(true).unwrap();
                    let stream = mio::net::TcpStream::from_std(std_stream);
                    let mut link = wire::FastLink::new(
                        stream,
                        &oms_profile,
                        seq,
                        BatchingConfig {
                            batch_size: 1,
                            busy_poll: false,
                            ..BatchingConfig::default()
                        },
                    )
                    .unwrap();
                    let mut receiver = wire::Receiver::new(Version::Fix44);
                    while !stop_oms_c.load(Ordering::Relaxed)
                        && !link.is_disconnected()
                        && Instant::now() < deadline
                    {
                        let closed = receiver
                            .read_and_process(&mut link, |msg_type, _, _| {
                                if msg_type == b"D" {
                                    orders_at_oms_c.fetch_add(1, Ordering::Relaxed);
                                }
                                Ok(())
                            })
                            .unwrap();
                        let _ = link.flush_tx();
                        if closed {
                            break;
                        }
                        let _ = link.poll_once(Duration::from_millis(10));
                    }
                    seq = link.session.sequence_numbers();
                } else {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("dead_broker.sqlite3")).unwrap();
        let init_id = store
            .save_profile(
                None,
                &Profile {
                    name: "ClientToOMS".into(),
                    version: Version::Fix44,
                    sender: "CLI_IN".into(),
                    target: "OMS_IN".into(),
                    role: Role::Initiator,
                    address: oms_addr,
                    heartbeat: 30,
                    dictionary: None,
                },
            )
            .unwrap();
        let acc_id = store
            .save_profile(
                None,
                &Profile {
                    name: "DownBroker".into(),
                    version: Version::Fix44,
                    sender: "BRK_OUT".into(),
                    target: "OMS_OUT".into(),
                    role: Role::Acceptor,
                    address: broker_addr,
                    heartbeat: 30,
                    dictionary: None,
                },
            )
            .unwrap();

        let cfg = LoadConfig {
            name: "Should Not Run".into(),
            dma: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            schedule: ScheduleKind::MaxBurst { count: 10 },
            warmup_secs: 0.0,
            drain_timeout_secs: 1.0,
            batching: BatchingConfig {
                batch_size: 1,
                busy_poll: false,
                ..BatchingConfig::default()
            },
            ..LoadConfig::default()
        };

        // 1. Persistent mode refuses immediately when broker acceptor is not Active.
        let mut coord = LoadCoordinator::default();
        coord
            .connect_sessions(&store, &[init_id], &[acc_id])
            .unwrap();
        let err = coord.start(&store, cfg.clone()).unwrap_err().to_string();
        assert!(err.contains("DownBroker"), "unexpected error: {err}");
        assert_eq!(orders_at_oms.load(Ordering::Relaxed), 0);
        coord.disconnect_sessions();

        // 2. One-shot mode also blocks at the readiness barrier and sends ZERO orders.
        coord.start(&store, cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "dead broker one-shot timed out");
            thread::sleep(Duration::from_millis(20));
        }
        let st = coord.status();
        let err = st.last_error.expect("expected broker-down error");
        assert!(err.contains("DownBroker"), "unexpected error: {err}");
        assert_eq!(orders_at_oms.load(Ordering::Relaxed), 0);
        assert!(report::list_reports(&store).unwrap().is_empty());

        stop_oms.store(true, Ordering::Relaxed);
        let _ = oms_thread.join();
    }

    /// Runs `count` new orders against a loopback acceptor and returns each captured `35=D` body.
    #[allow(clippy::too_many_lines)]
    fn capture_new_orders(
        version: Version,
        orders: OrderMixConfig,
        count: u64,
    ) -> Vec<Vec<(u32, String)>> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<Vec<(u32, String)>>::new()));
        let captured_c = Arc::clone(&captured);

        let peer = thread::spawn(move || {
            let peer_profile = Profile {
                name: "TagInspector".into(),
                version,
                sender: "BRK".into(),
                target: "CLI".into(),
                role: Role::Acceptor,
                address: addr,
                heartbeat: 30,
                dictionary: None,
            };
            let (std_stream, _) = listener.accept().unwrap();
            std_stream.set_nonblocking(true).unwrap();
            let stream = mio::net::TcpStream::from_std(std_stream);
            let mut link = wire::FastLink::new(
                stream,
                &peer_profile,
                fix_session::SequenceNumbers::default(),
                BatchingConfig {
                    batch_size: 1,
                    busy_poll: false,
                    ..BatchingConfig::default()
                },
            )
            .unwrap();
            let mut receiver = wire::Receiver::new(Version::Fix44);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !link.is_disconnected() && Instant::now() < deadline {
                let closed = receiver
                    .read_and_process(&mut link, |msg_type, fields, link_ref| {
                        if msg_type == b"D" {
                            let pairs: Vec<(u32, String)> = fields
                                .iter()
                                .map(|(t, v)| (t, String::from_utf8_lossy(v).into_owned()))
                                .collect();
                            captured_c.lock().unwrap().push(pairs);
                            let cl_id = wire::tag_str(fields, 11).unwrap().to_owned();
                            let sym = wire::tag_str(fields, 55).unwrap().to_owned();
                            let side = wire::tag_str(fields, 54).unwrap().to_owned();
                            let qty = wire::tag_str(fields, 38).unwrap().to_owned();
                            let exec_type = if version == Version::Fix42 {
                                b"2".as_slice()
                            } else {
                                b"F".as_slice()
                            };
                            link_ref.queue_app_frame(b"8", |body, _| {
                                body.field(37, b"ORD1");
                                body.field(11, cl_id.as_bytes());
                                body.field(17, b"EX1");
                                if version == Version::Fix42 {
                                    body.field(20, b"0");
                                }
                                body.field(150, exec_type);
                                body.field(39, b"2");
                                body.field(55, sym.as_bytes());
                                body.field(54, side.as_bytes());
                                body.field(38, qty.as_bytes());
                                body.field(151, b"0");
                                body.field(14, qty.as_bytes());
                                body.field(6, b"190.00");
                                body.field(32, qty.as_bytes());
                                body.field(31, b"190.00");
                            })?;
                        }
                        Ok(())
                    })
                    .unwrap();
                let _ = link.flush_tx();
                if closed {
                    break;
                }
                let _ = link.poll_once(Duration::from_millis(5));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("tags.sqlite3")).unwrap();
        let init_id = store
            .save_profile(
                None,
                &Profile {
                    name: "TagClient".into(),
                    version,
                    sender: "CLI".into(),
                    target: "BRK".into(),
                    role: Role::Initiator,
                    address: addr,
                    heartbeat: 30,
                    dictionary: None,
                },
            )
            .unwrap();
        let cfg = LoadConfig {
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: Vec::new(),
            schedule: ScheduleKind::MaxBurst { count },
            warmup_secs: 0.0,
            drain_timeout_secs: 3.0,
            orders,
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };
        let mut coord = LoadCoordinator::default();
        coord.start(&store, cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        peer.join().unwrap();

        captured.lock().unwrap().clone()
    }

    #[test]
    fn account_tag_1_and_customer_tag_109_or_448_are_encoded_independently() {
        for version in [Version::Fix42, Version::Fix44] {
            let orders = OrderMixConfig {
                symbols: "AAPL".into(),
                account: "ACCT-1".into(),
                customer: "CUST-99".into(),
                ..OrderMixConfig::default()
            };
            let msgs = capture_new_orders(version, orders, 1);
            assert_eq!(msgs.len(), 1);
            let tags = &msgs[0];
            assert!(
                tags.iter().any(|(t, v)| *t == 1 && v == "ACCT-1"),
                "{version:?} missing tag 1: {tags:?}"
            );
            if version == Version::Fix42 {
                assert!(
                    tags.iter().any(|(t, v)| *t == 109 && v == "CUST-99"),
                    "FIX 4.2 missing tag 109: {tags:?}"
                );
                assert!(!tags.iter().any(|(t, _)| *t == 453));
            } else {
                assert!(
                    tags.iter().any(|(t, v)| *t == 453 && v == "1")
                        && tags.iter().any(|(t, v)| *t == 448 && v == "CUST-99")
                        && tags.iter().any(|(t, v)| *t == 447 && v == "D")
                        && tags.iter().any(|(t, v)| *t == 452 && v == "3"),
                    "FIX 4.4 missing Parties group: {tags:?}"
                );
                assert!(!tags.iter().any(|(t, _)| *t == 109));
            }
        }
    }

    #[test]
    fn new_orders_rotate_through_the_customer_list_round_robin() {
        for version in [Version::Fix42, Version::Fix44] {
            let orders = OrderMixConfig {
                symbols: "AAPL".into(),
                customer: " C1, ,C2 ".into(),
                ..OrderMixConfig::default()
            };
            let tag = if version == Version::Fix42 { 109 } else { 448 };
            let sent: Vec<String> = capture_new_orders(version, orders, 5)
                .iter()
                .map(|tags| {
                    let values: Vec<_> = tags.iter().filter(|(t, _)| *t == tag).collect();
                    assert_eq!(values.len(), 1, "{version:?} needs one customer: {tags:?}");
                    values[0].1.clone()
                })
                .collect();
            assert_eq!(sent, ["C1", "C2", "C1", "C2", "C1"], "{version:?}");
        }
    }

    #[derive(Clone)]
    #[allow(clippy::struct_excessive_bools)]
    struct MockOmsConfig {
        forward_delay: Duration,
        return_delay: Duration,
        pace_between_orders: Duration,
        rewrite_cl_ord_id: bool,
        emit_secondary_cl_ord_id: bool,
        rewrite_exec_id: bool,
        emit_secondary_exec_id: bool,
        send_pending_new: bool,
        reject_symbol: Option<String>,
    }

    struct MockOmsHandle {
        client_addr: std::net::SocketAddr,
        broker_addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl MockOmsHandle {
        fn stop(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.join.take() {
                let _ = h.join();
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn spawn_mock_oms(cfg: MockOmsConfig) -> MockOmsHandle {
        use std::collections::{HashMap, VecDeque};

        #[derive(Clone)]
        struct PendingForward {
            due: Instant,
            client_cl_id: String,
            street_cl_id: String,
            sym: String,
            side: String,
            qty: String,
            ord_type: String,
            price: Option<String>,
        }

        #[derive(Clone)]
        struct PendingReturn {
            due: Instant,
            client_cl_id: String,
            ord_id: String,
            exec_id: String,
            broker_exec_id: String,
            exec_type: String,
            ord_status: String,
            sym: String,
            side: String,
            qty: String,
            leaves: String,
            cum: String,
            avg_px: String,
            last_qty: Option<String>,
            last_px: Option<String>,
        }

        let client_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        client_listener.set_nonblocking(true).unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        // Reserve an ephemeral port for FIXTester's Fast-Broker acceptor.
        let broker_addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let join = thread::spawn(move || {
            let cli_prof = Profile {
                name: "OMS-In".into(),
                version: Version::Fix44,
                sender: "OMS_IN".into(),
                target: "CLI_IN".into(),
                role: Role::Acceptor,
                address: client_addr,
                heartbeat: 30,
                dictionary: None,
            };
            let brk_prof = Profile {
                name: "OMS-Out".into(),
                version: Version::Fix44,
                sender: "OMS_OUT".into(),
                target: "BRK_OUT".into(),
                role: Role::Initiator,
                address: broker_addr,
                heartbeat: 30,
                dictionary: None,
            };
            let batch = BatchingConfig {
                batch_size: 1,
                busy_poll: false,
                ..BatchingConfig::default()
            };

            let mut cli_link: Option<wire::FastLink> = None;
            let mut brk_link: Option<wire::FastLink> = None;
            let mut cli_rx = wire::Receiver::new(Version::Fix44);
            let mut brk_rx = wire::Receiver::new(Version::Fix44);
            let mut cli_seq = fix_session::SequenceNumbers::default();
            let mut brk_seq = fix_session::SequenceNumbers::default();
            let mut street_to_client: HashMap<String, String> = HashMap::new();
            let mut fwd_q: VecDeque<PendingForward> = VecDeque::new();
            let mut ret_q: VecDeque<PendingReturn> = VecDeque::new();
            let mut street_seq = 0u64;
            let mut exec_seq = 0u64;
            let mut next_forward_slot = Instant::now();

            while !stop_c.load(Ordering::Relaxed) {
                if cli_link.is_none()
                    && let Ok((std_s, _)) = client_listener.accept()
                {
                    let _ = std_s.set_nonblocking(true);
                    let stream = mio::net::TcpStream::from_std(std_s);
                    if let Ok(l) = wire::FastLink::new_with_auto_match(
                        stream,
                        &cli_prof,
                        cli_seq,
                        batch.clone(),
                        true,
                    ) {
                        cli_rx = wire::Receiver::new(Version::Fix44);
                        cli_link = Some(l);
                    }
                }
                if brk_link.is_none()
                    && let Ok(stream) =
                        wire::connect_nonblocking(broker_addr, Duration::from_millis(50))
                    && let Ok(l) = wire::FastLink::new_with_auto_match(
                        stream,
                        &brk_prof,
                        brk_seq,
                        batch.clone(),
                        true,
                    )
                {
                    brk_rx = wire::Receiver::new(Version::Fix44);
                    brk_link = Some(l);
                }

                // Read client inbound 35=D orders.
                let mut cli_closed = false;
                if let Some(ref mut cl) = cli_link {
                    let res = cli_rx.read_and_process(cl, |msg_type, fields, cl_ref| {
                        if msg_type != b"D" {
                            return Ok(());
                        }
                        let client_cl_id = wire::tag_str(fields, 11).unwrap_or_default().to_owned();
                        let sym = wire::tag_str(fields, 55).unwrap_or("AAPL").to_owned();
                        let side = wire::tag_str(fields, 54).unwrap_or("1").to_owned();
                        let qty = wire::tag_str(fields, 38).unwrap_or("100").to_owned();
                        let ord_type = wire::tag_str(fields, 40).unwrap_or("2").to_owned();
                        let price = wire::tag_str(fields, 44).map(ToOwned::to_owned);

                        if cfg.reject_symbol.as_deref() == Some(sym.as_str()) {
                            exec_seq += 1;
                            let ex = format!("OMS-REJ-{exec_seq}");
                            cl_ref.queue_app_frame(b"8", |body, _| {
                                body.field(37, b"OMS-NONE");
                                body.field(11, client_cl_id.as_bytes());
                                body.field(17, ex.as_bytes());
                                body.field(150, b"8");
                                body.field(39, b"8");
                                body.field(55, sym.as_bytes());
                                body.field(54, side.as_bytes());
                                body.field(38, qty.as_bytes());
                                body.field(151, b"0");
                                body.field(14, b"0");
                                body.field(6, b"0");
                                body.field(58, b"OMS Risk Limit Reject");
                            })?;
                            return Ok(());
                        }

                        if cfg.send_pending_new {
                            exec_seq += 1;
                            let ex = format!("OMS-PN-{exec_seq}");
                            cl_ref.queue_app_frame(b"8", |body, _| {
                                body.field(37, b"OMS-PENDING");
                                body.field(11, client_cl_id.as_bytes());
                                body.field(17, ex.as_bytes());
                                body.field(150, b"A");
                                body.field(39, b"A");
                                body.field(55, sym.as_bytes());
                                body.field(54, side.as_bytes());
                                body.field(38, qty.as_bytes());
                                body.field(151, qty.as_bytes());
                                body.field(14, b"0");
                                body.field(6, b"0");
                            })?;
                        }

                        street_seq += 1;
                        let street_cl_id = if cfg.rewrite_cl_ord_id {
                            format!("OMS-ST-{street_seq}")
                        } else {
                            client_cl_id.clone()
                        };
                        street_to_client.insert(street_cl_id.clone(), client_cl_id.clone());
                        let now_t = Instant::now();
                        let base_due = now_t + cfg.forward_delay;
                        let due = if cfg.pace_between_orders.is_zero() {
                            base_due
                        } else {
                            let slotted = base_due.max(next_forward_slot);
                            next_forward_slot = slotted + cfg.pace_between_orders;
                            slotted
                        };
                        fwd_q.push_back(PendingForward {
                            due,
                            client_cl_id,
                            street_cl_id,
                            sym,
                            side,
                            qty,
                            ord_type,
                            price,
                        });
                        Ok(())
                    });
                    let _ = cl.flush_tx();
                    if matches!(res, Ok(true) | Err(_)) || cl.is_disconnected() {
                        cli_seq = cl.session.sequence_numbers();
                        cli_closed = true;
                    }
                }
                if cli_closed {
                    cli_link = None;
                }

                // Forward due orders to street broker.
                if let Some(ref mut bl) = brk_link
                    && bl.is_active()
                {
                    let now_t = Instant::now();
                    while let Some(front) = fwd_q.front() {
                        if front.due > now_t {
                            break;
                        }
                        let item = fwd_q.pop_front().unwrap();
                        let _ = bl.queue_app_frame(b"D", |body, ts| {
                            body.field(11, item.street_cl_id.as_bytes());
                            if cfg.emit_secondary_cl_ord_id {
                                body.field(526, item.client_cl_id.as_bytes());
                            }
                            body.field(55, item.sym.as_bytes());
                            body.field(54, item.side.as_bytes());
                            body.field(60, ts);
                            body.field(38, item.qty.as_bytes());
                            body.field(40, item.ord_type.as_bytes());
                            if let Some(ref px) = item.price {
                                body.field(44, px.as_bytes());
                            }
                        });
                    }
                    let _ = bl.flush_tx();
                }

                // Read street broker 35=8 execution reports.
                let mut brk_closed = false;
                if let Some(ref mut bl) = brk_link {
                    let res = brk_rx.read_and_process(bl, |msg_type, fields, _| {
                        if msg_type != b"8" {
                            return Ok(());
                        }
                        let street_cl_id = wire::tag_str(fields, 11).unwrap_or_default();
                        let client_cl_id = street_to_client
                            .get(street_cl_id)
                            .cloned()
                            .unwrap_or_else(|| street_cl_id.to_owned());
                        let broker_exec_id =
                            wire::tag_str(fields, 17).unwrap_or_default().to_owned();
                        exec_seq += 1;
                        let exec_id = if cfg.rewrite_exec_id {
                            format!("OMS-EX-{exec_seq}")
                        } else {
                            broker_exec_id.clone()
                        };
                        ret_q.push_back(PendingReturn {
                            due: Instant::now() + cfg.return_delay,
                            client_cl_id,
                            ord_id: wire::tag_str(fields, 37).unwrap_or("ORD").to_owned(),
                            exec_id,
                            broker_exec_id,
                            exec_type: wire::tag_str(fields, 150).unwrap_or("0").to_owned(),
                            ord_status: wire::tag_str(fields, 39).unwrap_or("0").to_owned(),
                            sym: wire::tag_str(fields, 55).unwrap_or("AAPL").to_owned(),
                            side: wire::tag_str(fields, 54).unwrap_or("1").to_owned(),
                            qty: wire::tag_str(fields, 38).unwrap_or("100").to_owned(),
                            leaves: wire::tag_str(fields, 151).unwrap_or("0").to_owned(),
                            cum: wire::tag_str(fields, 14).unwrap_or("0").to_owned(),
                            avg_px: wire::tag_str(fields, 6).unwrap_or("0").to_owned(),
                            last_qty: wire::tag_str(fields, 32).map(ToOwned::to_owned),
                            last_px: wire::tag_str(fields, 31).map(ToOwned::to_owned),
                        });
                        Ok(())
                    });
                    let _ = bl.flush_tx();
                    if matches!(res, Ok(true) | Err(_)) || bl.is_disconnected() {
                        brk_seq = bl.session.sequence_numbers();
                        brk_closed = true;
                    }
                }
                if brk_closed {
                    brk_link = None;
                }

                // Deliver due execution reports back to client.
                if let Some(ref mut cl) = cli_link
                    && cl.is_active()
                {
                    let now_t = Instant::now();
                    while let Some(front) = ret_q.front() {
                        if front.due > now_t {
                            break;
                        }
                        let item = ret_q.pop_front().unwrap();
                        let _ = cl.queue_app_frame(b"8", |body, _| {
                            body.field(37, item.ord_id.as_bytes());
                            body.field(11, item.client_cl_id.as_bytes());
                            body.field(17, item.exec_id.as_bytes());
                            if cfg.emit_secondary_exec_id {
                                body.field(527, item.broker_exec_id.as_bytes());
                            }
                            body.field(150, item.exec_type.as_bytes());
                            body.field(39, item.ord_status.as_bytes());
                            body.field(55, item.sym.as_bytes());
                            body.field(54, item.side.as_bytes());
                            body.field(38, item.qty.as_bytes());
                            body.field(151, item.leaves.as_bytes());
                            body.field(14, item.cum.as_bytes());
                            body.field(6, item.avg_px.as_bytes());
                            if let Some(ref lq) = item.last_qty {
                                body.field(32, lq.as_bytes());
                            }
                            if let Some(ref lp) = item.last_px {
                                body.field(31, lp.as_bytes());
                            }
                        });
                    }
                    let _ = cl.flush_tx();
                }

                thread::sleep(Duration::from_millis(5));
            }
        });

        MockOmsHandle {
            client_addr,
            broker_addr,
            stop,
            join: Some(join),
        }
    }

    fn setup_oms_profiles(store: &mut Store, oms: &MockOmsHandle) -> (i64, i64) {
        let init_id = store
            .save_profile(
                None,
                &Profile {
                    name: "ClientToOMS".into(),
                    version: Version::Fix44,
                    sender: "CLI_IN".into(),
                    target: "OMS_IN".into(),
                    role: Role::Initiator,
                    address: oms.client_addr,
                    heartbeat: 30,
                    dictionary: None,
                },
            )
            .unwrap();
        let acc_id = store
            .save_profile(
                None,
                &Profile {
                    name: "BrokerFromOMS".into(),
                    version: Version::Fix44,
                    sender: "BRK_OUT".into(),
                    target: "OMS_OUT".into(),
                    role: Role::Acceptor,
                    address: oms.broker_addr,
                    heartbeat: 30,
                    dictionary: None,
                },
            )
            .unwrap();
        (init_id, acc_id)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn realistic_oms_rewritten_ids_smoke_and_benchmark_populate_all_dma_columns() {
        let oms = spawn_mock_oms(MockOmsConfig {
            forward_delay: Duration::from_millis(45),
            return_delay: Duration::from_millis(45),
            pace_between_orders: Duration::ZERO,
            rewrite_cl_ord_id: true,
            emit_secondary_cl_ord_id: false,
            rewrite_exec_id: true,
            emit_secondary_exec_id: false,
            send_pending_new: true,
            reject_symbol: None,
        });
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("oms_dma.sqlite3")).unwrap();
        let (init_id, acc_id) = setup_oms_profiles(&mut store, &oms);

        let mut coord = LoadCoordinator::default();
        coord
            .connect_sessions(&store, &[init_id], &[acc_id])
            .unwrap();
        let wait_active = Instant::now() + Duration::from_secs(10);
        while !coord.status().sessions.iter().all(|s| s.active) {
            assert!(Instant::now() < wait_active, "OMS sessions did not log on");
            thread::sleep(Duration::from_millis(15));
        }

        // 1. Smoke Test (1/sym) through realistic OMS that rewrites BOTH ClOrdID and ExecID.
        let mut smoke_cfg = LoadConfig {
            dma: true,
            dma_pending_new: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            orders: OrderMixConfig {
                symbols: "AAPL,MSFT,NVDA".into(),
                ..OrderMixConfig::default()
            },
            ..LoadConfig::default()
        };
        smoke_cfg.broker.partial_fills = 1;
        smoke_cfg.broker.full_fill_remainder = true;
        coord.start_smoke_test(&store, smoke_cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "OMS smoke test timed out");
            thread::sleep(Duration::from_millis(15));
        }
        let st = coord.status();
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
        let smoke = st.latest_smoke.expect("expected SmokeTestReport");
        assert!(smoke.passed, "OMS smoke failed: {}", smoke.summary);
        assert_eq!(smoke.orders_sent, 3);
        assert_eq!(smoke.acked, 3);
        assert_eq!(smoke.filled, 3);
        assert!(
            smoke.summary.contains("OMS ID-translated"),
            "{}",
            smoke.summary
        );
        for o in &smoke.orders {
            assert_eq!(o.status, "Filled");
            assert!(o.ack_us.is_some(), "missing New->Ack: {o:?}");
            assert!(o.fill_us.is_some(), "missing New->Fill: {o:?}");
            assert!(
                o.dma_forward_us.is_some_and(|us| us >= 35_000),
                "bad DMA Fwd: {o:?}"
            );
            assert!(
                o.dma_ack_return_us.is_some_and(|us| us >= 35_000),
                "bad DMA Ack: {o:?}"
            );
            assert!(
                o.dma_fill_return_us.is_some_and(|us| us >= 35_000),
                "bad DMA Fill: {o:?}"
            );
            assert!(o.dma_matched && o.dma_translated);
            assert!(
                o.broker_cl_ord_id
                    .as_deref()
                    .is_some_and(|s| s.starts_with("OMS-ST-"))
            );
        }

        // 2. Immediately run a full DMA Load Benchmark (12 orders, < 100 samples) on the same persistent sessions.
        let mut bench_cfg = LoadConfig {
            name: "Realistic OMS DMA Run".into(),
            dma: true,
            dma_pending_new: true,
            keep_connected: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            schedule: ScheduleKind::MaxBurst { count: 12 },
            warmup_secs: 0.0,
            drain_timeout_secs: 10.0,
            batching: BatchingConfig {
                batch_size: 4,
                busy_poll: false,
                ..BatchingConfig::default()
            },
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };
        bench_cfg.broker.partial_fills = 1;
        bench_cfg.broker.full_fill_remainder = true;
        coord.start(&store, bench_cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "OMS benchmark timed out");
            thread::sleep(Duration::from_millis(15));
        }
        let st = coord.status();
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
        let rep = st.latest_report.expect("expected BenchmarkReport");
        assert_eq!(rep.status, "Passed", "warnings: {:?}", rep.warnings);
        assert_eq!(rep.funnel.orders_sent, 12);
        assert_eq!(rep.funnel.acked, 12);
        assert_eq!(rep.funnel.full_fills, 12);
        assert_eq!(rep.ack_service.count, 12);
        let dma = rep.dma.as_ref().expect("expected DmaReport");
        assert!(
            !dma.diagnostics.has_errors(),
            "{}",
            dma.diagnostics.summary()
        );
        assert!(dma.diagnostics.has_translations());
        assert_eq!(dma.order_forward.count, 12);
        assert_eq!(dma.ack_return.count, 12);
        assert_eq!(dma.fill_return.count, 24);
        assert_eq!(dma.combined_ack.count, 12);
        assert_eq!(dma.pending_new.as_ref().unwrap().count, 12);
        assert!(dma.order_forward.p50_us >= 35_000);
        assert!(dma.ack_return.p50_us >= 35_000);

        // Even with < 100 samples, HTML report shows real measured latencies (never hides them behind '—').
        let html = report::render_html_report(&rep);
        assert!(html.contains("DMA correlation: complete"));
        assert!(
            !html.contains(">p99 —<"),
            "small DMA run hid p99 KPI behind dash"
        );

        coord.disconnect_sessions();
        oms.stop();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn slow_oms_exceeding_drain_timeout_completes_via_activity_drain_and_reports_waiting_status() {
        // 8 orders paced 180ms apart = ~1.5s total drain, which is 3x the 0.5s drain_timeout_secs!
        // Activity-resetting drain must keep waiting as long as responses keep arriving.
        let oms = spawn_mock_oms(MockOmsConfig {
            forward_delay: Duration::from_millis(60),
            return_delay: Duration::from_millis(60),
            pace_between_orders: Duration::from_millis(160),
            rewrite_cl_ord_id: false,
            emit_secondary_cl_ord_id: false,
            rewrite_exec_id: false,
            emit_secondary_exec_id: false,
            send_pending_new: false,
            reject_symbol: None,
        });
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("slow_oms.sqlite3")).unwrap();
        let (init_id, acc_id) = setup_oms_profiles(&mut store, &oms);

        let mut coord = LoadCoordinator::default();
        coord
            .connect_sessions(&store, &[init_id], &[acc_id])
            .unwrap();
        let wait_active = Instant::now() + Duration::from_secs(10);
        while !coord.status().sessions.iter().all(|s| s.active) {
            assert!(Instant::now() < wait_active);
            thread::sleep(Duration::from_millis(15));
        }

        let mut cfg = LoadConfig {
            name: "Slow OMS Activity Drain".into(),
            dma: true,
            keep_connected: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            schedule: ScheduleKind::MaxBurst { count: 8 },
            warmup_secs: 0.0,
            drain_timeout_secs: 0.5,
            batching: BatchingConfig {
                batch_size: 1,
                busy_poll: false,
                ..BatchingConfig::default()
            },
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };
        cfg.broker.partial_fills = 0;
        cfg.broker.full_fill_remainder = true;

        coord.start(&store, cfg).unwrap();
        let mut saw_draining_phase = false;
        let mut saw_waiting_detail = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while coord.is_running() {
            assert!(Instant::now() < deadline, "slow OMS run timed out");
            let st = coord.status();
            if st.phase == "Draining" {
                saw_draining_phase = true;
            }
            if st.waiting_for.contains("Waiting for") && st.waiting_for.contains("draining") {
                saw_waiting_detail = true;
            }
            thread::sleep(Duration::from_millis(25));
        }

        assert!(
            saw_draining_phase,
            "expected phase to transition to Draining"
        );
        assert!(
            saw_waiting_detail,
            "expected live waiting_for to explain what FIXTester is waiting for"
        );
        let st = coord.status();
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
        let rep = st.latest_report.expect("expected BenchmarkReport");
        assert_eq!(rep.status, "Passed", "warnings: {:?}", rep.warnings);
        assert!(
            rep.duration_secs >= 1.1,
            "expected slow drain >= 1.1s, got {:.2}s",
            rep.duration_secs
        );
        assert_eq!(rep.funnel.orders_sent, 8);
        assert_eq!(rep.funnel.acked, 8);
        assert_eq!(rep.funnel.full_fills, 8);
        assert_eq!(rep.funnel.unacked_or_orphan, 0);
        let dma = rep.dma.as_ref().unwrap();
        assert_eq!(dma.order_forward.count, 8);
        assert_eq!(dma.ack_return.count, 8);
        assert_eq!(dma.fill_return.count, 8);
        assert!(
            !dma.diagnostics.has_errors(),
            "{}",
            dma.diagnostics.summary()
        );

        coord.disconnect_sessions();
        oms.stop();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ack_only_smoke_finishes_promptly_and_oms_pre_broker_reject_preserves_dma_correlation() {
        let oms = spawn_mock_oms(MockOmsConfig {
            forward_delay: Duration::from_millis(30),
            return_delay: Duration::from_millis(30),
            pace_between_orders: Duration::ZERO,
            rewrite_cl_ord_id: true,
            emit_secondary_cl_ord_id: true,
            rewrite_exec_id: true,
            emit_secondary_exec_id: true,
            send_pending_new: false,
            reject_symbol: Some("BADSYM".into()),
        });
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("oms_ack_rej.sqlite3")).unwrap();
        let (init_id, acc_id) = setup_oms_profiles(&mut store, &oms);

        let mut coord = LoadCoordinator::default();
        coord
            .connect_sessions(&store, &[init_id], &[acc_id])
            .unwrap();
        let wait_active = Instant::now() + Duration::from_secs(10);
        while !coord.status().sessions.iter().all(|s| s.active) {
            assert!(Instant::now() < wait_active);
            thread::sleep(Duration::from_millis(15));
        }

        // 1. Ack-only Fast-Broker Smoke Test must finish promptly (NOT wait 15s for fills).
        let mut smoke_cfg = LoadConfig {
            dma: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            orders: OrderMixConfig {
                symbols: "AAPL,MSFT".into(),
                ..OrderMixConfig::default()
            },
            ..LoadConfig::default()
        };
        smoke_cfg.broker.auto_ack = true;
        smoke_cfg.broker.partial_fills = 0;
        smoke_cfg.broker.full_fill_remainder = false;
        let t0 = Instant::now();
        coord.start_smoke_test(&store, smoke_cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(15));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "Ack-only smoke hung waiting for non-existent fills: {elapsed:?}"
        );
        let smoke = coord.status().latest_smoke.unwrap();
        assert!(smoke.passed, "ack-only smoke failed: {}", smoke.summary);
        assert_eq!(smoke.acked, 2);
        assert_eq!(smoke.filled, 0);
        assert!(smoke.orders.iter().all(|o| o.ack_us.is_some()
            && o.dma_forward_us.is_some()
            && o.dma_ack_return_us.is_some()));

        // 2. OMS pre-broker reject on BADSYM must NOT trigger DMA correlation errors for accepted AAPL orders.
        let mut cfg = LoadConfig {
            name: "OMS Reject + DMA".into(),
            dma: true,
            keep_connected: true,
            initiator_profile_ids: vec![init_id],
            acceptor_profile_ids: vec![acc_id],
            schedule: ScheduleKind::MaxBurst { count: 4 },
            warmup_secs: 0.0,
            drain_timeout_secs: 5.0,
            orders: OrderMixConfig {
                symbols: "AAPL,BADSYM".into(),
                ..OrderMixConfig::default()
            },
            sla: SlaTargets::default(),
            ..LoadConfig::default()
        };
        cfg.broker.partial_fills = 0;
        cfg.broker.full_fill_remainder = true;
        coord.start(&store, cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(15));
        }
        let rep = coord.status().latest_report.unwrap();
        assert_eq!(rep.funnel.orders_sent, 4);
        assert_eq!(rep.funnel.acked, 2);
        assert_eq!(rep.funnel.full_fills, 2);
        assert_eq!(rep.funnel.rejected, 2);
        let dma = rep.dma.as_ref().unwrap();
        assert!(
            !dma.diagnostics.has_errors(),
            "{}",
            dma.diagnostics.summary()
        );
        assert_eq!(dma.diagnostics.oms_rejected_orders, 2);
        assert_eq!(dma.order_forward.count, 2);
        assert_eq!(dma.ack_return.count, 2);
        assert_eq!(dma.fill_return.count, 2);

        coord.disconnect_sessions();
        oms.stop();
    }

    #[test]
    fn fmt_secs_and_time_delta_format_human_readable_benchmarks() {
        assert_eq!(fmt_secs(0.0), "0.00 s");
        assert_eq!(fmt_secs(0.000_42), "420 µs");
        assert_eq!(fmt_secs(0.125), "125.00 ms");
        assert_eq!(fmt_secs(4.321), "4.32 s");
        assert_eq!(fmt_secs(83.4), "1m 23.4s");

        let (faster, ok) = fmt_time_delta(3.0, 6.0).unwrap();
        assert!(ok);
        assert!(faster.contains("-3.00 s"), "{faster}");
        assert!(faster.contains("-50.0%"), "{faster}");
        assert!(faster.contains("2.00× faster"), "{faster}");

        let (slower, ok) = fmt_time_delta(6.0, 3.0).unwrap();
        assert!(!ok);
        assert!(slower.contains("+3.00 s"), "{slower}");
        assert!(slower.contains("+100.0%"), "{slower}");
        assert!(slower.contains("2.00× slower"), "{slower}");

        assert!(fmt_time_delta(1.0, 0.0).is_none());
    }

    #[test]
    fn completion_secs_measures_first_sent_to_last_response_excluding_idle_drain() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("completion.sqlite3")).unwrap();
        let pair = store.create_loopback_pair().unwrap();

        // Configure a broker with 1 partial fill and NO full fill so orders stay open
        // and sit through the 0.6s idle drain timeout after the last reply arrives.
        let config = LoadConfig {
            name: "Completion Time Check".into(),
            initiator_profile_ids: vec![pair.initiator_id],
            acceptor_profile_ids: vec![pair.acceptor_id],
            schedule: ScheduleKind::MaxBurst { count: 20 },
            injection: InjectionMode::OpenLoop,
            warmup_secs: 0.0,
            drain_timeout_secs: 0.6,
            broker: FastBrokerConfig {
                auto_ack: true,
                partial_fills: 1,
                full_fill_remainder: false,
                ..FastBrokerConfig::default()
            },
            ..LoadConfig::default()
        };
        let mut coord = LoadCoordinator::default();
        coord.start(&store, config).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord.is_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let rep = coord.status().latest_report.unwrap();
        assert_eq!(rep.funnel.orders_sent, 20);
        assert_eq!(rep.funnel.acked, 20);
        assert_eq!(rep.funnel.partial_fills, 20);
        let comp = rep
            .completion_secs
            .expect("expected completion_secs to be recorded");
        assert!(comp > 0.0, "expected positive completion_secs, got {comp}");
        assert!(
            rep.duration_secs >= 0.55,
            "expected wall duration to include idle drain, got {:.3}s",
            rep.duration_secs
        );
        assert!(
            comp < rep.duration_secs - 0.3,
            "expected completion_secs ({comp:.4}s) to exclude idle drain timeout (wall {:.4}s)",
            rep.duration_secs
        );
        assert_eq!(rep.total_test_secs(), Some(comp));

        // Legacy reports (no completion_secs) never fall back to drain-inclusive wall time.
        let mut legacy = rep.clone();
        legacy.completion_secs = None;
        assert_eq!(legacy.total_test_secs(), None);

        // Exports include Total Test Time.
        let html = report::render_html_report(&rep);
        assert!(html.contains("Total Test Time"), "HTML missing KPI card");
        assert!(
            html.contains("1st sent → last reply"),
            "HTML missing completion time note"
        );
        let csv = report::render_csv_report(&rep);
        assert!(
            csv.contains("# TotalTestTimeSecs,"),
            "CSV missing TotalTestTimeSecs header"
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum Steps {
        Pass,
        Fail,
        NoSamples,
        None,
    }

    /// One initiator that sent 10 orders, each acked and filled, with the given samples and steps.
    fn verdict_outcome(samples: bool, steps: Steps) -> InitiatorOutcome {
        let mut histograms = WorkerHistograms::new().unwrap();
        if samples {
            for _ in 0..10 {
                metrics::record_us(&mut histograms.ack_service, 100);
            }
        }
        let step = |index: usize, p99_us: u64| StepSummary {
            step_index: index,
            target_rate: 5,
            achieved_rate: 5.0,
            orders_sent: 5,
            p50_us: p99_us,
            p99_us,
            p99_9_us: p99_us,
            ..StepSummary::default()
        };
        InitiatorOutcome {
            stats: SessionStats {
                orders_sent: 10,
                acks: 10,
                full_fills: 10,
                ..SessionStats::default()
            },
            final_seq: fix_session::SequenceNumbers::default(),
            histograms: Some(histograms),
            time_series: Vec::new(),
            intervals_ns: Some(BTreeMap::new()),
            series_secs: 1.0,
            step_summaries: match steps {
                Steps::Pass => vec![step(1, 100), step(2, 100)],
                Steps::Fail => vec![step(1, 100), step(2, 5_000)],
                Steps::NoSamples => vec![step(1, 100), step(2, 0)],
                Steps::None => Vec::new(),
            },
            step_ack_us: Vec::new(),
            reject_reasons: BTreeMap::new(),
            warmup_orders: 0,
            replaces_acked: 0,
            cancels_acked: 0,
            steady_secs: 1.0,
            injection_secs: 1.0,
            first_sent_at: None,
            last_response_at: None,
            open_acked: 0,
            smoke_traces: Vec::new(),
        }
    }

    #[test]
    fn second_percentiles_pool_samples_even_with_unequal_initiator_volume() {
        let worker = |us, count| {
            let mut outcome = verdict_outcome(false, Steps::None);
            outcome.time_series.push(TimeSeriesPoint {
                second: 0,
                timed_acks: count,
                p99_us: us,
                ..TimeSeriesPoint::default()
            });
            outcome.intervals_ns.as_mut().unwrap().insert(
                "ack_service".into(),
                BTreeMap::from([(0, measurements::Bins(vec![(us * 1000, count)]))]),
            );
            outcome
        };
        let report = assemble_report(
            &RunIdentity::new(1, 1),
            1.0,
            &LoadConfig::default(),
            &[worker(420, 50000), worker(2400, 3)],
            &[],
            None,
            false,
        )
        .unwrap();
        let p = &report.time_series[0];
        assert_eq!(
            (p.timed_acks, p.p50_us, p.p99_us, p.p99_9_us),
            (50003, 420, 420, 420)
        );
    }

    /// Every combination of SLA limit, samples, ladder step verdicts and abort follows one rule:
    /// the run passes, and the CLI exits 0, only if it was not aborted and each set limit had data
    /// and passed at run level and at every step.
    #[test]
    fn a_run_passes_only_when_not_aborted_and_every_set_limit_was_checked_and_passed_at_every_step()
    {
        let ladder = ScheduleKind::StepLadder {
            start_rate: 5,
            end_rate: 10,
            step_rate: 5,
            step_secs: 1.0,
            drain_secs: 0.0,
            stop_at_first_fail: false,
        };
        for limits in [false, true] {
            for samples in [false, true] {
                for steps in [Steps::Pass, Steps::Fail, Steps::NoSamples, Steps::None] {
                    for aborted in [false, true] {
                        let config = LoadConfig {
                            initiator_profile_ids: vec![1],
                            schedule: ladder.clone(),
                            sla: SlaTargets {
                                max_p99_ack_us: limits.then_some(1_000),
                                ..SlaTargets::default()
                            },
                            ..LoadConfig::default()
                        };
                        let report = assemble_report(
                            &RunIdentity::new(1, 1),
                            1.0,
                            &config,
                            &[verdict_outcome(samples, steps)],
                            &[],
                            None,
                            aborted,
                        )
                        .unwrap();
                        let case = format!(
                            "limits={limits} samples={samples} steps={steps:?} aborted={aborted}"
                        );
                        let sla_ok = !limits || (samples && matches!(steps, Steps::Pass));
                        assert_eq!(report.sla_passed, sla_ok, "{case}: {:?}", report.sla_checks);
                        assert_eq!(report.succeeded(), sla_ok && !aborted, "{case}");
                        let expected = match (aborted, sla_ok) {
                            (true, _) => "Aborted",
                            (false, true) => "Passed",
                            (false, false) => "SLA Failed",
                        };
                        assert_eq!(report.status, expected, "{case}: {:?}", report.warnings);
                    }
                }
            }
        }
    }
}
