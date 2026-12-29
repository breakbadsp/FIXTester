//! High-speed open-loop / closed-loop FIX Initiator load generator worker.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use fix_codec::Body;
use fix_dict::Version;
use fix_session::SequenceNumbers;

use crate::model::now;
use crate::store::{SavedProfile, Store};
use crate::{Result, invalid};

use super::capacity::StepDrain;
use super::config::{
    BatchingConfig, InjectionMode, LifecycleTrigger, LoadConfig, ScheduleKind, SideMix,
};
use super::dma::{DmaTracker, OrderSignature, ReplyKind};
use super::metrics::{
    SessionStats, StepSummary, TimeSeriesPoint, WorkerHistograms, new_hist, record_us,
};
use super::wire::{FastLink, FastRng, Receiver, connect_nonblocking, tag_str};
use super::{BrokerReadiness, LoadSessionSnapshot};

/// A send this far behind its scheduled time counts as a pacing slip.
const PACING_SLIP_US: u64 = 1_000;

pub(super) const STAGE_CONNECTING: u8 = 0;
pub(super) const STAGE_WAITING_BROKER: u8 = 1;
pub(super) const STAGE_WARMUP: u8 = 2;
pub(super) const STAGE_SENDING: u8 = 3;
pub(super) const STAGE_DRAINING: u8 = 4;

/// Lock-free live counters updated by workers for real-time UI dashboards.
#[derive(Debug, Default)]
pub struct LiveCounters {
    pub(super) origin: std::sync::OnceLock<(Instant, u64)>,
    pub(super) dma: Option<std::sync::Mutex<DmaTracker>>,
    pub(super) ladder: super::ladder::LadderGate,
    pub stage: AtomicU8,
    pub drain_started_ms: AtomicU64,
    pub last_activity_ms: AtomicU64,
    pub orders_sent: AtomicU64,
    pub warmup_orders: AtomicU64,
    pub replaces_sent: AtomicU64,
    pub cancels_sent: AtomicU64,
    pub acked: AtomicU64,
    pub partial_fills: AtomicU64,
    pub full_fills: AtomicU64,
    pub rejected: AtomicU64,
    pub broker_received: AtomicU64,
    pub broker_sent: AtomicU64,
    pub dma_forward_matched: AtomicU64,
    pub dma_ack_matched: AtomicU64,
    pub dma_fill_matched: AtomicU64,
    pub inflight: AtomicU64,
    pub latest_p50_us: AtomicU64,
    pub latest_p99_us: AtomicU64,
    pub latest_p99_9_us: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct SmokeOrderTrace {
    pub symbol: String,
    pub cl_ord_id: String,
    pub side: String,
    pub qty: u64,
    pub price: Option<String>,
    pub ack_us: Option<u64>,
    pub fill_us: Option<u64>,
    pub partial_fills: u64,
    pub full_filled: bool,
    pub rejected: bool,
    pub reject_reason: Option<String>,
}

#[derive(Debug)]
pub struct InitiatorOutcome {
    pub stats: SessionStats,
    pub final_seq: SequenceNumbers,
    pub histograms: Option<WorkerHistograms>,
    pub time_series: Vec<TimeSeriesPoint>,
    pub(super) intervals_ns: Option<super::interval::Series>,
    pub step_summaries: Vec<StepSummary>,
    pub(super) step_ack_us: Vec<super::measurements::Bins>,
    pub reject_reasons: BTreeMap<String, u64>,
    pub warmup_orders: u64,
    pub replaces_acked: u64,
    pub cancels_acked: u64,
    pub series_secs: f64,
    pub steady_secs: f64,
    pub injection_secs: f64,
    pub first_sent_at: Option<Instant>,
    pub last_response_at: Option<Instant>,
    pub open_acked: u64,
    pub smoke_traces: Vec<SmokeOrderTrace>,
}

#[derive(Debug)]
pub struct InitiatorRunJob {
    pub run_tag: String,
    pub config: LoadConfig,
    pub smoke_mode: bool,
    pub live: Arc<LiveCounters>,
    pub stop: Arc<AtomicBool>,
    pub abort: Arc<AtomicBool>,
    pub done_tx: mpsc::Sender<InitiatorOutcome>,
}

#[derive(Debug)]
pub enum InitiatorCommand {
    StartRun(InitiatorRunJob),
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct LiveOrder {
    active_cl_ord_id: String,
    replace_cl_ord_id: Option<String>,
    cancel_cl_ord_id: Option<String>,
    symbol: String,
    side: u8,
    qty: u64,
    price_cents: u64,
    scheduled_at: Instant,
    sent_at: Instant,
    warmup: bool,
    step_idx: usize,
    acked: bool,
    /// First Ack, fill, reject, or cancel seen: the order no longer holds its step's drain.
    answered: bool,
    first_fill_seen: bool,
    terminal: bool,
    want_replace: bool,
    want_cancel: bool,
    replace_sent: bool,
    cancel_sent: bool,
    replace_sent_at: Option<Instant>,
    cancel_sent_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DelayedAction {
    Replace,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ScheduledAction {
    cl_ord_id: String,
    action: DelayedAction,
}

struct SchedulePlan {
    steps: Vec<RateStep>,
    cur_step: usize,
    step_start: Instant,
    sent_in_step: u64,
    finished: bool,
    is_burst: bool,
    count_interval: Option<f64>,
    /// Drain between steps: the longest wait for a finished step's orders to drain.
    drain_limit: Option<Duration>,
    phase: StepPhase,
    /// Steps whose send window ended and that are not yet reported to the ladder gate.
    ended: Vec<usize>,
    /// The gate ended the run after a step that did not pass.
    stopped_early: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepPhase {
    Sending,
    /// The current step's send window ended at `since`; wait for its orders to drain.
    Draining {
        since: Instant,
        next_dma_check: Instant,
    },
    /// The current step is reported; wait for the gate to release the next step.
    Waiting,
}

struct RateStep {
    first_sent_ms: Option<u64>,
    rate_per_sec: u64,
    target_orders: u64,
    step_secs: f64,
    actual_elapsed_secs: f64,
    hist: hdrhistogram::Histogram<u64>,
    actual_sent: u64,
    actual_rejects: u64,
    pacing_slips: u64,
    max_pacing_drift_us: u64,
    /// Link backpressure counter at this step's last send.
    backpressure_seen: u64,
    /// Orders of this step that got their first reply.
    answered: u64,
    drain: Option<StepDrain>,
}

impl RateStep {
    fn new(rate_per_sec: u64, target_orders: u64, step_secs: f64) -> Result<Self> {
        Ok(Self {
            rate_per_sec,
            target_orders,
            step_secs,
            first_sent_ms: None,
            actual_elapsed_secs: 0.0,
            hist: new_hist()?,
            actual_sent: 0,
            actual_rejects: 0,
            pacing_slips: 0,
            max_pacing_drift_us: 0,
            backpressure_seen: 0,
            answered: 0,
            drain: None,
        })
    }
}

impl SchedulePlan {
    #[allow(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn from_kind(kind: &ScheduleKind, start: Instant) -> Result<Self> {
        let mut steps = Vec::new();
        let mut is_burst = false;
        let mut drain_limit = None;
        match *kind {
            ScheduleKind::CountInDuration {
                count,
                duration_secs,
            } => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rate = ((count as f64) / duration_secs.max(0.01)).round().max(1.0) as u64;
                steps.push(RateStep::new(rate, count, duration_secs)?);
            }
            ScheduleKind::TargetRate {
                rate_per_sec,
                duration_secs,
            } => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let target_orders = ((rate_per_sec as f64) * duration_secs).round().max(1.0) as u64;
                steps.push(RateStep::new(rate_per_sec, target_orders, duration_secs)?);
            }
            ScheduleKind::StepLadder {
                start_rate,
                end_rate,
                step_rate,
                step_secs,
                drain_secs,
                ..
            } => {
                drain_limit = (drain_secs > 0.0).then(|| Duration::from_secs_f64(drain_secs));
                let mut r = start_rate;
                let inc = step_rate.max(1);
                while r <= end_rate && steps.len() < 256 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let target_orders = ((r as f64) * step_secs).round().max(1.0) as u64;
                    steps.push(RateStep::new(r, target_orders, step_secs)?);
                    match r.checked_add(inc) {
                        Some(next) if next > r => r = next,
                        _ => break,
                    }
                }
            }
            ScheduleKind::MaxBurst { count } => {
                is_burst = true;
                steps.push(RateStep::new(0, count, 0.0)?);
            }
        }
        Ok(Self {
            steps,
            cur_step: 0,
            step_start: start,
            sent_in_step: 0,
            finished: false,
            is_burst,
            count_interval: match kind {
                ScheduleKind::CountInDuration {
                    count,
                    duration_secs,
                } => Some(*duration_secs / *count as f64),
                _ => None,
            },
            drain_limit,
            phase: StepPhase::Sending,
            ended: Vec::new(),
            stopped_early: false,
        })
    }

    fn current_target_rate(&self) -> u64 {
        self.steps.get(self.cur_step).map_or(0, |s| s.rate_per_sec)
    }

    #[allow(clippy::cast_precision_loss)]
    fn next_deadline(&self, step: &RateStep) -> Instant {
        let interval = self
            .count_interval
            .unwrap_or_else(|| 1.0 / step.rate_per_sec as f64);
        self.step_start + Duration::from_secs_f64(self.sent_in_step as f64 * interval)
    }

    fn next_due(&mut self, now: Instant) -> Option<(Instant, usize)> {
        if self.phase != StepPhase::Sending {
            return None;
        }
        while let Some(step) = self.steps.get(self.cur_step) {
            let elapsed = now.saturating_duration_since(self.step_start).as_secs_f64();
            let ladder = self.steps.len() > 1;
            if ladder && elapsed >= step.step_secs {
                // The step rate uses the send window only, never the drain after it.
                let window = Duration::from_secs_f64(step.step_secs);
                self.steps[self.cur_step].actual_elapsed_secs = step.step_secs;
                if self.drain_limit.is_some() {
                    let since = self.step_start + window;
                    self.phase = StepPhase::Draining {
                        since,
                        next_dma_check: since,
                    };
                    return None;
                }
                self.ended.push(self.cur_step);
                self.step_start += window;
                self.cur_step += 1;
                self.sent_in_step = 0;
                continue;
            }
            if self.sent_in_step >= step.target_orders {
                self.finished = !ladder;
                return None;
            }
            let scheduled = if self.is_burst {
                now
            } else {
                self.next_deadline(step)
            };
            return (now >= scheduled).then_some((scheduled, self.cur_step));
        }
        self.finished = true;
        None
    }

    fn injection_secs(&self, elapsed: Duration) -> f64 {
        if self.finished {
            // After a stop at the first failing step, only the steps that ran count.
            let ran = if self.stopped_early {
                self.cur_step + 1
            } else {
                self.steps.len()
            };
            elapsed
                .as_secs_f64()
                .max(self.steps.iter().take(ran).map(|s| s.step_secs).sum())
        } else {
            elapsed.as_secs_f64()
        }
    }

    fn finalize_current_step(&mut self, now: Instant) {
        if let Some(step) = self.steps.get_mut(self.cur_step)
            && step.actual_elapsed_secs <= 0.0
        {
            step.actual_elapsed_secs = now
                .saturating_duration_since(self.step_start)
                .as_secs_f64()
                .max(0.001);
        }
    }

    fn time_until_next(&self, now: Instant) -> Duration {
        if self.is_burst {
            return Duration::ZERO;
        }
        if self.phase != StepPhase::Sending {
            // Drain checks and the gate release need no socket event, so poll them often.
            return Duration::from_millis(1);
        }
        let Some(step) = self.steps.get(self.cur_step) else {
            return Duration::ZERO;
        };
        let deadline = if self.sent_in_step >= step.target_orders {
            self.step_start + Duration::from_secs_f64(step.step_secs)
        } else {
            self.next_deadline(step)
        };
        deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(5))
    }

    fn record_pacing(&mut self, step_idx: usize, drift_us: u64, backpressure_events: u64) {
        if let Some(step) = self.steps.get_mut(step_idx) {
            if drift_us > PACING_SLIP_US {
                step.pacing_slips += 1;
                step.max_pacing_drift_us = step.max_pacing_drift_us.max(drift_us);
            }
            step.backpressure_seen = backpressure_events;
        }
    }

    /// Starts the next step once the gate released it, or ends the run when the gate says stop.
    fn poll_release(&mut self, gate: &super::ladder::LadderGate, now: Instant) {
        if self.phase != StepPhase::Waiting || gate.released() <= self.cur_step {
            return;
        }
        if gate.stop_requested() {
            self.stopped_early = true;
            self.finished = true;
            return;
        }
        self.cur_step += 1;
        self.sent_in_step = 0;
        self.step_start = now;
        self.phase = StepPhase::Sending;
        self.finished = self.cur_step >= self.steps.len();
    }

    fn record_sent(&mut self, step_idx: usize) {
        self.sent_in_step += 1;
        if let Some(step) = self.steps.get_mut(step_idx) {
            step.first_sent_ms.get_or_insert_with(|| now().0);
            step.actual_sent += 1;
            self.finished = self.sent_in_step == step.target_orders && self.steps.len() == 1;
        }
    }
}

struct InitiatorState {
    saved: SavedProfile,
    cl_id_prefix: String,
    config: LoadConfig,
    symbols: Vec<String>,
    customers: Vec<String>,
    next_customer: usize,
    extra_tags: Vec<(u32, String)>,
    rng: FastRng,
    live: Arc<LiveCounters>,
    orders: HashMap<String, LiveOrder>,
    orig_to_root: HashMap<String, String>,
    delayed: BinaryHeap<Reverse<(Instant, ScheduledAction)>>,
    hists: WorkerHistograms,
    intervals: super::interval::Lifecycle,
    origin: Instant,
    time_series: Vec<TimeSeriesPoint>,
    cur_sec_point: TimeSeriesPoint,
    run_start: Instant,
    injection_secs: Option<f64>,
    first_sent_at: Option<Instant>,
    last_response_at: Option<Instant>,
    warmup_end: Instant,
    steady_start: Option<Instant>,
    reject_reasons: BTreeMap<String, u64>,
    stats: SessionStats,
    warmup_orders: u64,
    replaces_acked: u64,
    cancels_acked: u64,
    id_counter: u64,
    open_count: u64,
    last_inbound_activity: Instant,
    smoke_mode: bool,
    smoke_traces: Vec<SmokeOrderTrace>,
    smoke_index: HashMap<String, usize>,
}

fn error_outcome(saved: &SavedProfile, seq: SequenceNumbers, msg: String) -> InitiatorOutcome {
    InitiatorOutcome {
        stats: SessionStats {
            error: Some(msg),
            ..SessionStats::for_profile(saved)
        },
        final_seq: seq,
        histograms: None,
        intervals_ns: Some(BTreeMap::new()),
        time_series: Vec::new(),
        step_summaries: Vec::new(),
        step_ack_us: Vec::new(),
        reject_reasons: BTreeMap::new(),
        warmup_orders: 0,
        replaces_acked: 0,
        cancels_acked: 0,
        series_secs: 0.0,
        steady_secs: 0.0,
        injection_secs: 0.0,
        first_sent_at: None,
        last_response_at: None,
        open_acked: 0,
        smoke_traces: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn run_initiator_worker(
    saved: SavedProfile,
    mut seq: SequenceNumbers,
    auto_match: bool,
    run_tag: &str,
    config: LoadConfig,
    smoke_mode: bool,
    live: Arc<LiveCounters>,
    broker_readiness: Option<&BrokerReadiness>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> InitiatorOutcome {
    let saved_copy = saved.clone();
    match run_initiator_inner(
        saved,
        &mut seq,
        auto_match,
        run_tag,
        config,
        smoke_mode,
        live,
        broker_readiness,
        stop,
        abort,
    ) {
        Ok(outcome) => outcome,
        Err(err) => error_outcome(&saved_copy, seq, err.to_string()),
    }
}

fn connect_and_logon(
    saved: &SavedProfile,
    seq: &mut SequenceNumbers,
    auto_match: bool,
    batching: &BatchingConfig,
    abort: &AtomicBool,
) -> Result<(FastLink, Receiver)> {
    let max_attempts = if auto_match { 2 } else { 1 };
    let mut last_err = invalid("FIX session did not reach Active state.");
    for attempt in 0..max_attempts {
        let stream = connect_nonblocking(saved.profile.address, Duration::from_secs(5))?;
        let mut link = FastLink::new_with_auto_match(
            stream,
            &saved.profile,
            *seq,
            batching.clone(),
            auto_match,
        )?;
        let mut receiver = Receiver::new(saved.profile.dialect());
        let logon_deadline = Instant::now() + Duration::from_secs(5);
        let mut closed_during_logon = false;
        while !link.is_active() && !link.is_disconnected() && !abort.load(Ordering::Relaxed) {
            if Instant::now() >= logon_deadline {
                *seq = link.session.sequence_numbers();
                return Err(invalid("Timed out waiting for FIX Logon Active."));
            }
            link.poll_once(Duration::from_millis(10))?;
            if receiver.read_and_process(&mut link, |_, _, _| Ok(()))? {
                closed_during_logon = true;
                break;
            }
            link.flush_tx()?;
        }
        *seq = link.session.sequence_numbers();
        if link.is_active() {
            return Ok((link, receiver));
        }
        if auto_match
            && attempt + 1 < max_attempts
            && let Some(expected) = link.retry_next_sender
        {
            seq.next_sender = expected;
            continue;
        }
        last_err = if closed_during_logon {
            invalid("Peer closed connection during Logon.")
        } else {
            invalid("FIX session did not reach Active state.")
        };
        break;
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_initiator_inner(
    saved: SavedProfile,
    seq: &mut SequenceNumbers,
    auto_match: bool,
    run_tag: &str,
    config: LoadConfig,
    smoke_mode: bool,
    live: Arc<LiveCounters>,
    broker_readiness: Option<&BrokerReadiness>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<InitiatorOutcome> {
    live.stage.store(STAGE_CONNECTING, Ordering::Relaxed);
    let (mut link, mut receiver) =
        connect_and_logon(&saved, seq, auto_match, &config.batching, abort)?;

    // Wait for all Fast-Broker acceptors in this run to have an Active FIX session
    // before sending any orders so a dead broker link never wastes a benchmark run.
    if let Some(readiness) = broker_readiness {
        live.stage.store(STAGE_WAITING_BROKER, Ordering::Relaxed);
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        while !readiness.startup_complete()
            && !stop.load(Ordering::Relaxed)
            && !abort.load(Ordering::Relaxed)
            && !link.is_disconnected()
        {
            if Instant::now() >= ready_deadline {
                link.logout_and_wait(&mut receiver, abort);
                *seq = link.session.sequence_numbers();
                return Err(invalid(readiness.inactive_error()));
            }
            if receiver.read_and_process(&mut link, |_, _, _| Ok(()))? {
                *seq = link.session.sequence_numbers();
                return Err(invalid(
                    "Initiator peer disconnected while waiting for broker connection.",
                ));
            }
            link.flush_tx()?;
            link.poll_once(Duration::from_millis(10))?;
        }
        if !readiness.startup_complete() {
            link.logout_and_wait(&mut receiver, abort);
            *seq = link.session.sequence_numbers();
            return Err(invalid(readiness.inactive_error()));
        }
    }

    let outcome = run_initiator_on_link(
        saved,
        &mut link,
        &mut receiver,
        run_tag,
        config,
        smoke_mode,
        live,
        stop,
        abort,
    )?;
    link.logout_and_wait(&mut receiver, abort);
    *seq = link.session.sequence_numbers();
    Ok(InitiatorOutcome {
        final_seq: *seq,
        ..outcome
    })
}

/// Runs a single benchmark or smoke test on an already-Active `FastLink` without logging out.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_initiator_on_link(
    saved: SavedProfile,
    link: &mut FastLink,
    receiver: &mut Receiver,
    run_tag: &str,
    config: LoadConfig,
    smoke_mode: bool,
    live: Arc<LiveCounters>,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<InitiatorOutcome> {
    let symbols = config.symbol_list();
    let customers = config.customer_list();
    let extra_tags = config.parsed_additional_tags()?;
    let orders = HashMap::with_capacity(if smoke_mode { 64 } else { 16_384 });
    let orig_to_root = HashMap::with_capacity(if smoke_mode { 16 } else { 8_192 });
    let hists = WorkerHistograms::new()?;
    let intervals =
        super::interval::Lifecycle::new(config.initiator_profile_ids.len(), config.dma)?;
    let mut plan = SchedulePlan::from_kind(&config.schedule, Instant::now())?;
    let run_start = Instant::now();
    let origin = live.origin.get_or_init(|| (run_start, now().0)).0;
    live.last_activity_ms.store(now().0, Ordering::Relaxed);
    live.stage.store(
        if config.warmup_secs > 0.0 && !smoke_mode {
            STAGE_WARMUP
        } else {
            STAGE_SENDING
        },
        Ordering::Relaxed,
    );
    if let Some(dma) = &live.dma {
        let mut tracker = dma
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.start(origin, config.dma_pending_new)?;
        if smoke_mode {
            tracker.enable_per_order();
        }
    }
    plan.step_start = run_start;
    let warmup_end = run_start + Duration::from_secs_f64(config.warmup_secs.max(0.0));
    let tag_mix = run_tag
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(0x0100_0193) ^ u64::from(b));
    let seed = now().0 ^ saved.id.cast_unsigned().wrapping_mul(0x517c_c1b7) ^ tag_mix;
    let cl_id_prefix = format!(
        "{}{}-{run_tag}-",
        if smoke_mode { "S" } else { "L" },
        saved.id
    );
    let mut st = InitiatorState {
        stats: SessionStats::for_profile(&saved),
        saved,
        cl_id_prefix,
        config,
        symbols,
        customers,
        next_customer: 0,
        extra_tags,
        rng: FastRng::new(seed),
        live,
        orders,
        orig_to_root,
        delayed: BinaryHeap::new(),
        hists,
        intervals,
        origin,
        time_series: Vec::new(),
        cur_sec_point: TimeSeriesPoint::default(),
        run_start,
        injection_secs: None,
        first_sent_at: None,
        last_response_at: None,
        warmup_end,
        steady_start: None,
        reject_reasons: BTreeMap::new(),
        warmup_orders: 0,
        replaces_acked: 0,
        cancels_acked: 0,
        id_counter: 0,
        open_count: 0,
        last_inbound_activity: run_start,
        smoke_mode,
        smoke_traces: Vec::new(),
        smoke_index: HashMap::new(),
    };

    let run_res = run_active_and_drain(receiver, link, &mut st, &mut plan, stop, abort);
    let series_secs = origin.elapsed().as_secs_f64();
    plan.finalize_current_step(Instant::now());
    let _ = link.flush_tx();
    let final_seq = link.session.sequence_numbers();
    st.stats.error = run_res.err().map(|err| err.to_string());
    let steady_secs = st.steady_start.map_or(0.0, |s| s.elapsed().as_secs_f64());
    let injection_secs = st
        .injection_secs
        .unwrap_or_else(|| run_start.elapsed().as_secs_f64());
    st.intervals.settle();
    st.flush_second_bucket(plan.current_target_rate());
    st.stats.tx_msgs = link.tx_msgs;
    st.stats.rx_msgs = link.rx_msgs;
    st.stats.backpressure_events = link.backpressure_events;
    st.stats.max_write_stall_us = link.max_write_stall_us;
    st.stats.seq_gaps = link.seq_gaps;
    st.stats.unacked = st.open_count;

    let step_summaries = build_step_summaries(&plan);

    Ok(InitiatorOutcome {
        stats: st.stats,
        final_seq,
        histograms: Some(st.hists),
        time_series: st.time_series,
        intervals_ns: st.intervals.finish(),
        step_ack_us: plan
            .steps
            .iter()
            .take(step_summaries.len())
            .map(|s| (&s.hist).into())
            .collect(),
        step_summaries,
        reject_reasons: st.reject_reasons,
        warmup_orders: st.warmup_orders,
        replaces_acked: st.replaces_acked,
        cancels_acked: st.cancels_acked,
        series_secs,
        steady_secs,
        injection_secs,
        first_sent_at: st.first_sent_at,
        last_response_at: st.last_response_at,
        open_acked: st.orders.values().filter(|o| o.acked).count() as u64,
        smoke_traces: st.smoke_traces,
    })
}

/// Persistent Initiator worker that keeps its FIX connection Active across repeated
/// smoke tests and load benchmarks without disconnecting or requiring Clean Start.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn run_persistent_initiator_loop(
    saved: &SavedProfile,
    mut seq: SequenceNumbers,
    auto_match: bool,
    open_store: impl FnOnce() -> Result<Store>,
    cmd_rx: &mpsc::Receiver<InitiatorCommand>,
    state: &Arc<Mutex<LoadSessionSnapshot>>,
    shutdown: &Arc<AtomicBool>,
) {
    let idle_batching = BatchingConfig {
        batch_size: 1,
        busy_poll: false,
        flush_interval_us: 0,
        ..BatchingConfig::default()
    };
    let mut link: Option<FastLink> = None;
    let mut receiver = Receiver::new(saved.profile.dialect());
    let mut next_reconnect = Instant::now();
    update_init_state(state, "Connecting", false, seq, None);

    while !shutdown.load(Ordering::Relaxed) {
        if let Ok(InitiatorCommand::StartRun(job)) = cmd_rx.try_recv() {
            let member = super::ladder::LadderMember {
                live: Arc::clone(&job.live),
                profile_id: saved.id,
            };
            let outcome = if let Some(ref mut active_link) = link
                && active_link.is_active()
                && !active_link.is_disconnected()
            {
                active_link.set_batching(job.config.batching.clone());
                active_link.reset_run_stats();
                let res = run_initiator_on_link(
                    saved.clone(),
                    active_link,
                    &mut receiver,
                    &job.run_tag,
                    job.config,
                    job.smoke_mode,
                    job.live,
                    &job.stop,
                    &job.abort,
                );
                seq = active_link.session.sequence_numbers();
                active_link.set_batching(idle_batching.clone());
                if active_link.is_disconnected() {
                    link = None;
                    receiver = Receiver::new(saved.profile.dialect());
                    next_reconnect = Instant::now() + Duration::from_secs(1);
                    update_init_state(
                        state,
                        "Disconnected",
                        false,
                        seq,
                        Some("Peer disconnected during run.".into()),
                    );
                } else {
                    update_init_state(state, "Active", true, seq, None);
                }
                match res {
                    Ok(o) => o,
                    Err(err) => error_outcome(saved, seq, err.to_string()),
                }
            } else {
                error_outcome(
                    saved,
                    seq,
                    format!(
                        "Initiator '{}' ({}) is not Active.",
                        saved.profile.name, saved.profile.address
                    ),
                )
            };
            drop(member);
            let _ = job.done_tx.send(outcome);
            continue;
        }

        if let Some(ref mut active_link) = link {
            match receiver.read_and_process(active_link, |_, _, _| Ok(())) {
                Ok(true) => {
                    seq = active_link.session.sequence_numbers();
                    if auto_match && let Some(expected) = active_link.retry_next_sender {
                        seq.next_sender = expected;
                        next_reconnect = Instant::now();
                    } else {
                        next_reconnect = Instant::now() + Duration::from_secs(1);
                    }
                    link = None;
                    receiver = Receiver::new(saved.profile.dialect());
                    update_init_state(state, "Disconnected", false, seq, None);
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    seq = active_link.session.sequence_numbers();
                    link = None;
                    receiver = Receiver::new(saved.profile.dialect());
                    next_reconnect = Instant::now() + Duration::from_secs(1);
                    update_init_state(state, "Error", false, seq, Some(err.to_string()));
                    continue;
                }
            }
            if active_link.flush_tx().is_err() || active_link.is_disconnected() {
                seq = active_link.session.sequence_numbers();
                if auto_match && let Some(expected) = active_link.retry_next_sender {
                    seq.next_sender = expected;
                    next_reconnect = Instant::now();
                } else {
                    next_reconnect = Instant::now() + Duration::from_secs(1);
                }
                link = None;
                receiver = Receiver::new(saved.profile.dialect());
                update_init_state(state, "Disconnected", false, seq, None);
                continue;
            }
            seq = active_link.session.sequence_numbers();
            let active = active_link.is_active();
            update_init_state(
                state,
                if active { "Active" } else { "Logon" },
                active,
                seq,
                None,
            );
            let _ = active_link.poll_once(Duration::from_millis(10));
        } else if Instant::now() >= next_reconnect {
            update_init_state(state, "Connecting", false, seq, None);
            match connect_nonblocking(saved.profile.address, Duration::from_secs(2)) {
                Ok(stream) => {
                    match FastLink::new_with_auto_match(
                        stream,
                        &saved.profile,
                        seq,
                        idle_batching.clone(),
                        auto_match,
                    ) {
                        Ok(new_link) => {
                            receiver = Receiver::new(saved.profile.dialect());
                            seq = new_link.session.sequence_numbers();
                            update_init_state(state, "Logon", false, seq, None);
                            link = Some(new_link);
                        }
                        Err(err) => {
                            next_reconnect = Instant::now() + Duration::from_secs(1);
                            update_init_state(state, "Error", false, seq, Some(err.to_string()));
                        }
                    }
                }
                Err(err) => {
                    next_reconnect = Instant::now() + Duration::from_secs(1);
                    update_init_state(state, "Disconnected", false, seq, Some(err.to_string()));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    if let Some(ref mut active_link) = link {
        let abort_flag = AtomicBool::new(false);
        active_link.logout_and_wait(&mut receiver, &abort_flag);
        seq = active_link.session.sequence_numbers();
    }
    if let Ok(store) = open_store() {
        let _ = store.set_sequences(saved.id, seq.next_sender, seq.next_target);
    }
    update_init_state(state, "Disconnected", false, seq, None);
}

fn update_init_state(
    state: &Arc<Mutex<LoadSessionSnapshot>>,
    label: &str,
    active: bool,
    seq: SequenceNumbers,
    error: Option<String>,
) {
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.log_change(label, active, error.as_deref());
    label.clone_into(&mut guard.state);
    guard.active = active;
    guard.next_sender = seq.next_sender;
    guard.next_target = seq.next_target;
    guard.error = error;
}

#[allow(clippy::too_many_lines)]
fn run_active_and_drain(
    receiver: &mut Receiver,
    link: &mut FastLink,
    st: &mut InitiatorState,
    plan: &mut SchedulePlan,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    let mut drain_started: Option<Instant> = None;
    let mut last_drain_activity = Instant::now();
    let mut last_broker_rx = st.live.broker_received.load(Ordering::Relaxed);
    let mut last_broker_tx = st.live.broker_sent.load(Ordering::Relaxed);
    let ack_only_fast_broker = !st.config.acceptor_profile_ids.is_empty()
        && st.config.broker.auto_ack
        && !st.config.broker.full_fill_remainder
        && st.config.broker.partial_fills == 0
        && st.config.orders.cancel_pct == 0
        && st.config.orders.replace_pct == 0;
    let drain_idle_timeout = if st.config.drain_timeout_secs <= 0.0 {
        Duration::ZERO
    } else {
        let base = Duration::from_secs_f64(st.config.drain_timeout_secs);
        if !st.config.acceptor_profile_ids.is_empty() && st.config.broker.venue_delay_max_us > 0 {
            base.max(
                Duration::from_micros(st.config.broker.venue_delay_max_us) + Duration::from_secs(1),
            )
        } else {
            base
        }
    };

    while !abort.load(Ordering::Relaxed) && !link.is_disconnected() {
        let now_inst = Instant::now();
        if drain_started.is_none()
            && !st.smoke_mode
            && st.live.stage.load(Ordering::Relaxed) == STAGE_WARMUP
            && now_inst >= st.warmup_end
        {
            st.live.stage.store(STAGE_SENDING, Ordering::Relaxed);
        }
        st.advance_interval(now_inst, plan.current_target_rate());
        let closed = receiver.read_and_process(link, |msg_type, fields, link_ref| {
            st.on_inbound(msg_type, fields, link_ref, plan)
        })?;
        if closed {
            st.stats.disconnects += 1;
            break;
        }

        // Fire any delayed Replace/Cancel timers.
        if !st.delayed.is_empty() {
            st.fire_delayed_actions(link, Instant::now())?;
        }

        // Inject scheduled New orders unless stopped or finished.
        if !stop.load(Ordering::Relaxed) && !plan.finished {
            let mut sent_batch = 0usize;
            while sent_batch < st.config.batching.batch_size.max(8) {
                // Ladder deadlines still advance when the in-flight limit blocks new orders.
                let Some((scheduled_at, step_idx)) = plan.next_due(Instant::now()) else {
                    break;
                };
                if let InjectionMode::ClosedLoop { max_inflight } = st.config.injection
                    && st.open_count >= max_inflight as u64
                {
                    break;
                }
                let drift_us = st.send_new_order(link, scheduled_at, step_idx)?;
                plan.record_sent(step_idx);
                plan.record_pacing(step_idx, drift_us, link.backpressure_events);
                sent_batch += 1;
            }
        }

        if !stop.load(Ordering::Relaxed) && !plan.finished {
            st.advance_ladder(plan, Instant::now());
        }

        if link.should_flush_now() {
            link.flush_tx()?;
        }

        // Check transition into Drain phase.
        if (stop.load(Ordering::Relaxed) || plan.finished) && drain_started.is_none() {
            link.flush_tx()?;
            st.injection_secs = Some(plan.injection_secs(st.run_start.elapsed()));
            plan.finalize_current_step(Instant::now());
            let started = Instant::now();
            drain_started = Some(started);
            last_drain_activity = started;
            last_broker_rx = st.live.broker_received.load(Ordering::Relaxed);
            last_broker_tx = st.live.broker_sent.load(Ordering::Relaxed);
            st.live.stage.store(STAGE_DRAINING, Ordering::Relaxed);
            let _ = st.live.drain_started_ms.compare_exchange(
                0,
                now().0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            st.live.last_activity_ms.store(now().0, Ordering::Relaxed);
        }
        if drain_started.is_some() {
            let cur_broker_rx = st.live.broker_received.load(Ordering::Relaxed);
            let cur_broker_tx = st.live.broker_sent.load(Ordering::Relaxed);
            if st.last_inbound_activity > last_drain_activity {
                last_drain_activity = st.last_inbound_activity;
            }
            if cur_broker_rx != last_broker_rx || cur_broker_tx != last_broker_tx {
                last_broker_rx = cur_broker_rx;
                last_broker_tx = cur_broker_tx;
                last_drain_activity = Instant::now();
                st.live.last_activity_ms.store(now().0, Ordering::Relaxed);
            }
            let ack_only_done = ack_only_fast_broker
                && st.stats.acks.saturating_add(st.stats.rejects) >= st.stats.orders_sent;
            let deadline = last_drain_activity + drain_idle_timeout;
            if st.open_count == 0 || ack_only_done || Instant::now() >= deadline {
                break;
            }
        }

        let now = Instant::now();
        let mut wait = if drain_started.is_some() {
            let deadline = last_drain_activity + drain_idle_timeout;
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(5))
        } else if matches!(st.config.injection, InjectionMode::ClosedLoop { max_inflight }
            if st.open_count >= max_inflight as u64)
        {
            Duration::from_millis(5)
        } else {
            plan.time_until_next(now)
        };
        if let Some(Reverse((due, _))) = st.delayed.peek() {
            wait = wait.min(due.saturating_duration_since(now));
        }
        link.poll_once(wait)?;
    }
    Ok(())
}

impl InitiatorState {
    /// Reports finished steps to the ladder gate, drains the current step, and starts the
    /// next step when the gate releases it.
    fn advance_ladder(&mut self, plan: &mut SchedulePlan, now: Instant) {
        let gate = &self.live.ladder;
        let dma = self.live.dma.as_ref();
        for idx in std::mem::take(&mut plan.ended) {
            gate.arrive(self.saved.id, step_summary(plan, idx), dma);
        }
        match plan.phase {
            StepPhase::Sending => {}
            StepPhase::Draining {
                since,
                next_dma_check,
            } => {
                let idx = plan.cur_step;
                let step = &plan.steps[idx];
                let limit = plan.drain_limit.unwrap_or_default();
                let timed_out = now >= since + limit;
                let replied = step.answered >= step.actual_sent;
                let mut drained = replied && dma.is_none();
                if replied && !drained && (now >= next_dma_check || timed_out) {
                    // Scanning the DMA tracker costs a lock and a pass over open orders, so limit it.
                    drained = self.dma_in_flight(idx).is_empty();
                    plan.phase = StepPhase::Draining {
                        since,
                        next_dma_check: now + Duration::from_millis(10),
                    };
                }
                if drained || timed_out {
                    let open_orders = if drained { 0 } else { self.open_in_step(idx) };
                    plan.steps[idx].drain = Some(StepDrain {
                        secs: now.saturating_duration_since(since).as_secs_f64(),
                        open_orders,
                    });
                    plan.phase = StepPhase::Waiting;
                    gate.arrive(self.saved.id, step_summary(plan, idx), dma);
                }
            }
            StepPhase::Waiting => plan.poll_release(gate, now),
        }
    }

    fn dma_in_flight(&self, idx: usize) -> Vec<String> {
        dma_in_flight(self.live.dma.as_ref(), &self.cl_id_prefix, idx)
    }

    /// Orders of step `idx` with no reply yet, or with a DMA hop in flight. Each counts once.
    fn open_in_step(&self, idx: usize) -> u64 {
        let mut open: std::collections::HashSet<String> =
            self.dma_in_flight(idx).into_iter().collect();
        open.extend(
            self.orders
                .iter()
                .filter(|(_, o)| o.step_idx == idx && !o.answered)
                .map(|(id, _)| id.clone()),
        );
        open.len() as u64
    }

    fn next_cl_ord_id(&mut self, prefix: &str) -> String {
        self.id_counter += 1;
        let mut digits = itoa::Buffer::new();
        let seq = digits.format(self.id_counter);
        let mut out = String::with_capacity(self.cl_id_prefix.len() + prefix.len() + seq.len());
        out.push_str(&self.cl_id_prefix);
        out.push_str(prefix);
        out.push_str(seq);
        out
    }

    #[allow(clippy::too_many_lines)]
    fn send_new_order(
        &mut self,
        link: &mut FastLink,
        scheduled_at: Instant,
        step_idx: usize,
    ) -> Result<u64> {
        let sent_at = Instant::now();
        self.first_sent_at.get_or_insert(sent_at);
        let drift_us = u64::try_from(sent_at.saturating_duration_since(scheduled_at).as_micros())
            .unwrap_or(u64::MAX);
        if drift_us > PACING_SLIP_US {
            self.stats.pacing_slips += 1;
            self.stats.max_pacing_drift_us = self.stats.max_pacing_drift_us.max(drift_us);
        }

        let warmup = sent_at < self.warmup_end;
        if !warmup && self.steady_start.is_none() {
            self.steady_start = Some(sent_at);
        }

        let sym_idx = if self.config.orders.random_symbols {
            usize::try_from(self.rng.next_u64() % (self.symbols.len() as u64)).unwrap_or(0)
        } else {
            usize::try_from(self.id_counter % (self.symbols.len() as u64)).unwrap_or(0)
        };
        let symbol = self.symbols[sym_idx].clone();
        let side = match self.config.orders.side {
            SideMix::Buy => b'1',
            SideMix::Sell => b'2',
            SideMix::Mixed => {
                if self.id_counter.is_multiple_of(2) {
                    b'1'
                } else {
                    b'2'
                }
            }
        };
        let qty = self
            .rng
            .range_u64(self.config.orders.qty_min, self.config.orders.qty_max);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let min_cents = (self.config.orders.price_min * 100.0).round() as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_cents = (self.config.orders.price_max * 100.0).round() as u64;
        let price_cents = self
            .rng
            .range_u64(min_cents.max(1), max_cents.max(min_cents.max(1)));
        let cl_ord_id = self.next_cl_ord_id("N");
        if self.smoke_mode {
            let idx = self.smoke_traces.len();
            let price = (self.config.orders.order_type.trim() != "1")
                .then(|| format!("{}.{:02}", price_cents / 100, price_cents % 100));
            self.smoke_index.insert(cl_ord_id.clone(), idx);
            self.smoke_traces.push(SmokeOrderTrace {
                symbol: symbol.clone(),
                cl_ord_id: cl_ord_id.clone(),
                side: if side == b'2' { "Sell" } else { "Buy" }.into(),
                qty,
                price,
                ack_us: None,
                fill_us: None,
                partial_fills: 0,
                full_filled: false,
                rejected: false,
                reject_reason: None,
            });
        }

        if let Some(dma) = &self.live.dma {
            let side_str = if side == b'2' { "2" } else { "1" };
            let price_str = (self.config.orders.order_type.trim() != "1")
                .then(|| format!("{}.{:02}", price_cents / 100, price_cents % 100));
            let sig = OrderSignature::new(&symbol, side_str, qty, price_str.as_deref());
            dma.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .order_sent_with_meta(
                    &cl_ord_id,
                    sent_at,
                    warmup,
                    matches!(self.config.schedule, ScheduleKind::StepLadder { .. })
                        .then_some(step_idx as u64 + 1),
                    Some(sig),
                );
        }

        let customer_idx = self.next_customer;
        self.next_customer = (customer_idx + 1) % self.customers.len().max(1);
        link.queue_app_frame(b"D", |body, ts| {
            encode_new_order_body(
                body,
                self.saved.profile.version,
                &cl_ord_id,
                &symbol,
                side,
                qty,
                price_cents,
                &self.config.orders,
                self.customers.get(customer_idx).map_or("", String::as_str),
                &self.extra_tags,
                ts,
            );
        })?;

        let want_replace = self.rng.pct_hit(self.config.orders.replace_pct);
        let want_cancel = self.rng.pct_hit(self.config.orders.cancel_pct);
        if want_replace
            && let LifecycleTrigger::AfterDelayMs { delay_ms } = self.config.orders.replace_trigger
        {
            self.delayed.push(Reverse((
                sent_at + Duration::from_millis(delay_ms),
                ScheduledAction {
                    cl_ord_id: cl_ord_id.clone(),
                    action: DelayedAction::Replace,
                },
            )));
        }
        if want_cancel
            && let LifecycleTrigger::AfterDelayMs { delay_ms } = self.config.orders.cancel_trigger
        {
            self.delayed.push(Reverse((
                sent_at + Duration::from_millis(delay_ms),
                ScheduledAction {
                    cl_ord_id: cl_ord_id.clone(),
                    action: DelayedAction::Cancel,
                },
            )));
        }

        self.orders.insert(
            cl_ord_id.clone(),
            LiveOrder {
                active_cl_ord_id: cl_ord_id,
                replace_cl_ord_id: None,
                cancel_cl_ord_id: None,
                symbol,
                side,
                qty,
                price_cents,
                scheduled_at,
                sent_at,
                warmup,
                step_idx,
                acked: false,
                answered: false,
                first_fill_seen: false,
                terminal: false,
                want_replace,
                want_cancel,
                replace_sent: false,
                cancel_sent: false,
                replace_sent_at: None,
                cancel_sent_at: None,
            },
        );
        self.stats.orders_sent += 1;
        if warmup {
            self.warmup_orders += 1;
            self.live.warmup_orders.fetch_add(1, Ordering::Relaxed);
        }
        self.advance_interval(sent_at, self.cur_sec_point.target_rate);
        self.cur_sec_point.tx_orders += 1;
        self.open_count += 1;
        self.live.orders_sent.fetch_add(1, Ordering::Relaxed);
        self.live.inflight.fetch_add(1, Ordering::Relaxed);
        self.live.last_activity_ms.store(now().0, Ordering::Relaxed);
        Ok(drift_us)
    }

    fn fire_delayed_actions(&mut self, link: &mut FastLink, now_inst: Instant) -> Result<()> {
        while let Some(Reverse((due, _))) = self.delayed.peek() {
            if *due > now_inst {
                break;
            }
            if let Some(Reverse((_, item))) = self.delayed.pop() {
                match item.action {
                    DelayedAction::Replace => self.try_send_replace(link, &item.cl_ord_id)?,
                    DelayedAction::Cancel => self.try_send_cancel(link, &item.cl_ord_id)?,
                }
            }
        }
        Ok(())
    }

    fn try_send_replace(&mut self, link: &mut FastLink, root_id: &str) -> Result<()> {
        let Some(order) = self.orders.get_mut(root_id) else {
            return Ok(());
        };
        if order.terminal || order.replace_sent {
            return Ok(());
        }
        let new_qty = order
            .qty
            .saturating_add_signed(self.config.orders.replace_qty_delta)
            .max(1);
        let bps = i128::from(self.config.orders.replace_price_bps);
        let scaled = (i128::from(order.price_cents) * (10_000i128 + bps)) / 10_000i128;
        let new_px = u64::try_from(scaled.clamp(1, i128::from(u64::MAX / 2))).unwrap_or(1);
        let orig_cl_id = order.active_cl_ord_id.clone();
        let symbol = order.symbol.clone();
        let side = order.side;
        order.qty = new_qty;
        order.price_cents = new_px;
        order.replace_sent = true;
        let sent_at = Instant::now();
        order.replace_sent_at = Some(sent_at);

        let rep_id = self.next_cl_ord_id("R");
        if let Some(o) = self.orders.get_mut(root_id) {
            o.replace_cl_ord_id = Some(rep_id.clone());
        }
        self.orig_to_root.insert(rep_id.clone(), root_id.to_owned());

        link.queue_app_frame(b"G", |body, ts| {
            encode_replace_body(
                body,
                &rep_id,
                &orig_cl_id,
                &symbol,
                side,
                new_qty,
                new_px,
                &self.config.orders,
                ts,
            );
        })?;
        self.stats.replaces += 1;
        self.advance_interval(sent_at, self.cur_sec_point.target_rate);
        self.cur_sec_point.tx_replaces += 1;
        self.live.replaces_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn try_send_cancel(&mut self, link: &mut FastLink, root_id: &str) -> Result<()> {
        let Some(order) = self.orders.get_mut(root_id) else {
            return Ok(());
        };
        if order.terminal || order.cancel_sent {
            return Ok(());
        }
        let orig_cl_id = order.active_cl_ord_id.clone();
        let symbol = order.symbol.clone();
        let side = order.side;
        let qty = order.qty;
        order.cancel_sent = true;
        let sent_at = Instant::now();
        order.cancel_sent_at = Some(sent_at);

        let cxl_id = self.next_cl_ord_id("C");
        if let Some(o) = self.orders.get_mut(root_id) {
            o.cancel_cl_ord_id = Some(cxl_id.clone());
        }
        self.orig_to_root.insert(cxl_id.clone(), root_id.to_owned());

        link.queue_app_frame(b"F", |body, ts| {
            encode_cancel_body(body, &cxl_id, &orig_cl_id, &symbol, side, qty, ts);
        })?;
        self.stats.cancels += 1;
        self.advance_interval(sent_at, self.cur_sec_point.target_rate);
        self.cur_sec_point.tx_cancels += 1;
        self.live.cancels_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn on_inbound(
        &mut self,
        msg_type: &[u8],
        fields: fix_codec::Fields<'_>,
        link: &mut FastLink,
        plan: &mut SchedulePlan,
    ) -> Result<()> {
        let recv_at = Instant::now();
        self.advance_interval(recv_at, plan.current_target_rate());
        self.last_inbound_activity = recv_at;
        self.live.last_activity_ms.store(now().0, Ordering::Relaxed);
        if msg_type == b"8" {
            self.on_exec_report(fields, recv_at, link, plan)?;
        } else if msg_type == b"9" || msg_type == b"j" || msg_type == b"3" {
            if self.first_sent_at.is_some() {
                self.last_response_at = Some(recv_at);
            }
            self.stats.rejects += 1;
            self.cur_sec_point.rx_rejects += 1;
            self.live.rejected.fetch_add(1, Ordering::Relaxed);
            let reason = tag_str(fields, 58)
                .unwrap_or("Session/Business/Cancel Reject")
                .to_owned();
            *self.reject_reasons.entry(reason).or_insert(0) += 1;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn on_exec_report(
        &mut self,
        fields: fix_codec::Fields<'_>,
        recv_at: Instant,
        link: &mut FastLink,
        plan: &mut SchedulePlan,
    ) -> Result<()> {
        let cl_id = tag_str(fields, 11).unwrap_or_default();
        let exec_type = fields.get(150).unwrap_or_default();
        let ord_status = fields.get(39).unwrap_or_default();
        let last_qty: u64 = tag_str(fields, 32)
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if let Some(dma) = &self.live.dma {
            let mut tracker = dma
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if exec_type == b"A" || (exec_type.is_empty() && ord_status == b"A") {
                if self.orders.contains_key(cl_id) || cl_id.starts_with(&self.cl_id_prefix) {
                    self.last_response_at = Some(recv_at);
                }
                tracker.pending_new(cl_id, recv_at);
                return Ok(());
            }
            let kind = ReplyKind::from_report(exec_type, ord_status);
            let matched = tracker.response_received_with_meta(
                cl_id,
                tag_str(fields, 17).unwrap_or_default(),
                tag_str(fields, 527),
                kind,
                last_qty,
                recv_at,
                matches!(ord_status, b"2" | b"4" | b"8"),
            );
            match matched {
                Some(ReplyKind::Ack) => {
                    self.live.dma_ack_matched.fetch_add(1, Ordering::Relaxed);
                }
                Some(ReplyKind::PartialFill | ReplyKind::FullFill) => {
                    self.live.dma_fill_matched.fetch_add(1, Ordering::Relaxed);
                }
                None => {}
            }
        }
        let root_key = if self.orders.contains_key(cl_id) {
            std::borrow::Cow::Borrowed(cl_id)
        } else if let Some(r) = self.orig_to_root.get(cl_id) {
            std::borrow::Cow::Owned(r.clone())
        } else {
            let Some(orig_id) = tag_str(fields, 41) else {
                return Ok(());
            };
            if let Some(root) = self.orig_to_root.get(orig_id) {
                std::borrow::Cow::Owned(root.clone())
            } else {
                std::borrow::Cow::Borrowed(orig_id)
            }
        };

        let mut trigger_replace = false;
        let mut trigger_cancel = false;
        let mut became_terminal = false;

        if cl_id.starts_with(&self.cl_id_prefix) {
            self.last_response_at = Some(recv_at);
        }

        if let Some(order) = self.orders.get_mut(root_key.as_ref()) {
            self.last_response_at = Some(recv_at);
            let service = recv_at.saturating_duration_since(order.sent_at);
            let svc_us = u64::try_from(service.as_micros()).unwrap_or(u64::MAX);

            if (exec_type == b"0" || ord_status == b"0") && !order.acked {
                order.acked = true;
                self.stats.acks += 1;
                self.cur_sec_point.rx_acks += 1;
                self.live.acked.fetch_add(1, Ordering::Relaxed);
                if self.smoke_mode
                    && let Some(&idx) = self.smoke_index.get(root_key.as_ref())
                    && let Some(trace) = self.smoke_traces.get_mut(idx)
                {
                    trace.ack_us = Some(svc_us);
                }
                if !order.warmup {
                    record_us(&mut self.hists.ack_service, svc_us);
                    let corrected = recv_at.saturating_duration_since(order.scheduled_at);
                    let corr_us = u64::try_from(corrected.as_micros()).unwrap_or(u64::MAX);
                    record_us(&mut self.hists.ack_corrected, corr_us);
                    self.intervals.ack_service.record(service, svc_us);
                    self.intervals.ack_corrected.record(corrected, corr_us);
                    if let Some(step) = plan.steps.get_mut(order.step_idx) {
                        record_us(&mut step.hist, svc_us);
                    }
                }
                if order.want_replace
                    && self.config.orders.replace_trigger == LifecycleTrigger::OnAck
                {
                    trigger_replace = true;
                } else if order.want_cancel
                    && self.config.orders.cancel_trigger == LifecycleTrigger::OnAck
                {
                    trigger_cancel = true;
                }
            } else if exec_type == b"5" || ord_status == b"5" {
                self.replaces_acked += 1;
                if !cl_id.is_empty() {
                    cl_id.clone_into(&mut order.active_cl_ord_id);
                }
                if let Some(rep_t) = order.replace_sent_at
                    && !order.warmup
                {
                    let elapsed = recv_at.saturating_duration_since(rep_t);
                    let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                    record_us(&mut self.hists.replace_ack, us);
                    self.intervals.replace_ack.record(elapsed, us);
                }
                if ord_status == b"2" {
                    self.stats.full_fills += 1;
                    self.cur_sec_point.rx_fills += 1;
                    self.live.full_fills.fetch_add(1, Ordering::Relaxed);
                    mark_terminal(order, &mut self.open_count, &self.live);
                    became_terminal = true;
                } else if order.want_cancel
                    && !order.cancel_sent
                    && self.config.orders.cancel_trigger == LifecycleTrigger::OnAck
                {
                    trigger_cancel = true;
                }
            } else if exec_type == b"4" || ord_status == b"4" {
                self.cancels_acked += 1;
                if let Some(cxl_t) = order.cancel_sent_at
                    && !order.warmup
                {
                    let elapsed = recv_at.saturating_duration_since(cxl_t);
                    let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                    record_us(&mut self.hists.cancel_ack, us);
                    self.intervals.cancel_ack.record(elapsed, us);
                }
                mark_terminal(order, &mut self.open_count, &self.live);
                became_terminal = true;
            } else if exec_type == b"8" || ord_status == b"8" {
                self.stats.rejects += 1;
                self.cur_sec_point.rx_rejects += 1;
                self.live.rejected.fetch_add(1, Ordering::Relaxed);
                if let Some(step) = plan.steps.get_mut(order.step_idx) {
                    step.actual_rejects += 1;
                }
                let reason = tag_str(fields, 58)
                    .unwrap_or("Order Rejected (39=8)")
                    .to_owned();
                if self.smoke_mode
                    && let Some(&idx) = self.smoke_index.get(root_key.as_ref())
                    && let Some(trace) = self.smoke_traces.get_mut(idx)
                {
                    trace.rejected = true;
                    trace.reject_reason = Some(reason.clone());
                }
                *self.reject_reasons.entry(reason).or_insert(0) += 1;
                mark_terminal(order, &mut self.open_count, &self.live);
                became_terminal = true;
            } else if matches!(ord_status, b"1" | b"2") || matches!(exec_type, b"1" | b"2" | b"F") {
                if !order.first_fill_seen {
                    order.first_fill_seen = true;
                    if !order.warmup {
                        record_us(&mut self.hists.first_fill, svc_us);
                        self.intervals.first_fill.record(service, svc_us);
                    }
                    if order.want_cancel
                        && self.config.orders.cancel_trigger == LifecycleTrigger::AfterFirstPartial
                        && ord_status == b"1"
                    {
                        trigger_cancel = true;
                    }
                }
                if ord_status == b"2" || exec_type == b"2" {
                    self.stats.full_fills += 1;
                    self.cur_sec_point.rx_fills += 1;
                    self.live.full_fills.fetch_add(1, Ordering::Relaxed);
                    if self.smoke_mode
                        && let Some(&idx) = self.smoke_index.get(root_key.as_ref())
                        && let Some(trace) = self.smoke_traces.get_mut(idx)
                    {
                        trace.full_filled = true;
                        trace.fill_us = Some(svc_us);
                    }
                    if !order.warmup {
                        record_us(&mut self.hists.full_fill, svc_us);
                        self.intervals.full_fill.record(service, svc_us);
                    }
                    mark_terminal(order, &mut self.open_count, &self.live);
                    became_terminal = true;
                } else {
                    self.stats.partial_fills += 1;
                    self.cur_sec_point.rx_fills += 1;
                    self.live.partial_fills.fetch_add(1, Ordering::Relaxed);
                    if self.smoke_mode
                        && let Some(&idx) = self.smoke_index.get(root_key.as_ref())
                        && let Some(trace) = self.smoke_traces.get_mut(idx)
                    {
                        trace.partial_fills += 1;
                        if trace.fill_us.is_none() {
                            trace.fill_us = Some(svc_us);
                        }
                    }
                }
            }
            if !order.answered && (order.acked || order.first_fill_seen || order.terminal) {
                order.answered = true;
                if let Some(step) = plan.steps.get_mut(order.step_idx) {
                    step.answered += 1;
                }
            }
        }

        if became_terminal {
            if let Some(evicted) = self.orders.remove(root_key.as_ref()) {
                if let Some(rep_id) = evicted.replace_cl_ord_id {
                    self.orig_to_root.remove(&rep_id);
                }
                if let Some(cxl_id) = evicted.cancel_cl_ord_id {
                    self.orig_to_root.remove(&cxl_id);
                }
            }
            return Ok(());
        }

        if trigger_replace {
            self.try_send_replace(link, &root_key)?;
        }
        if trigger_cancel {
            self.try_send_cancel(link, &root_key)?;
        }
        Ok(())
    }

    fn advance_interval(&mut self, at: Instant, target: u64) {
        let second = at.saturating_duration_since(self.origin).as_secs();
        if second > self.cur_sec_point.second {
            self.flush_second_bucket(target);
            self.cur_sec_point.second = second;
        }
        self.cur_sec_point.target_rate = target;
    }

    fn flush_second_bucket(&mut self, target_rate: u64) {
        let mut pt = std::mem::take(&mut self.cur_sec_point);
        pt.inflight = self.open_count;
        pt.target_rate = target_rate;
        if !self.intervals.ack_service.us().is_empty() {
            pt.timed_acks = self.intervals.ack_service.us().len();
            pt.p50_us = self.intervals.ack_service.us().value_at_quantile(0.50);
            pt.p99_us = self.intervals.ack_service.us().value_at_quantile(0.99);
            pt.p99_9_us = self.intervals.ack_service.us().value_at_quantile(0.999);
            self.live.latest_p50_us.store(pt.p50_us, Ordering::Relaxed);
            self.live.latest_p99_us.store(pt.p99_us, Ordering::Relaxed);
            self.live
                .latest_p99_9_us
                .store(pt.p99_9_us, Ordering::Relaxed);
        }
        self.intervals.flush(pt.second);
        self.time_series.push(pt);
    }
}

fn mark_terminal(order: &mut LiveOrder, open_count: &mut u64, live: &LiveCounters) {
    if !order.terminal {
        order.terminal = true;
        *open_count = open_count.saturating_sub(1);
        let _ = live
            .inflight
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }
}

/// DMA orders with ClOrdID `prefix` sent in step `idx` (0-based) that have a hop still in flight.
fn dma_in_flight(
    dma: Option<&std::sync::Mutex<DmaTracker>>,
    prefix: &str,
    idx: usize,
) -> Vec<String> {
    dma.map_or_else(Vec::new, |dma| {
        dma.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .step_in_flight(idx as u64 + 1, prefix)
            .map(str::to_owned)
            .collect()
    })
}

fn step_summary(plan: &SchedulePlan, idx: usize) -> StepSummary {
    build_step_summaries(plan).swap_remove(idx)
}

fn build_step_summaries(plan: &SchedulePlan) -> Vec<StepSummary> {
    if plan.steps.len() <= 1 {
        return Vec::new();
    }
    // The link counts backpressure for the whole run; each step gets the events since the previous step's last send.
    let mut backpressure_before = 0;
    // Steps after a stop at the first failing step never ran.
    let ran = if plan.stopped_early {
        plan.cur_step + 1
    } else {
        plan.steps.len()
    };
    plan.steps[..ran.min(plan.steps.len())]
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let elapsed = if s.actual_elapsed_secs > 0.0 {
                s.actual_elapsed_secs
            } else {
                s.step_secs
            };
            #[allow(clippy::cast_precision_loss)]
            let achieved = if elapsed > 0.0 {
                (s.actual_sent as f64) / elapsed
            } else {
                0.0
            };
            StepSummary {
                step_index: i + 1,
                first_sent_ms: s.first_sent_ms,
                target_rate: s.rate_per_sec,
                achieved_rate: achieved,
                orders_sent: s.actual_sent,
                p50_us: if s.hist.is_empty() {
                    0
                } else {
                    s.hist.value_at_quantile(0.50)
                },
                p99_us: if s.hist.is_empty() {
                    0
                } else {
                    s.hist.value_at_quantile(0.99)
                },
                p99_9_us: if s.hist.is_empty() {
                    0
                } else {
                    s.hist.value_at_quantile(0.999)
                },
                rejects: s.actual_rejects,
                pacing_slips: s.pacing_slips,
                max_pacing_drift_us: s.max_pacing_drift_us,
                backpressure_events: if s.actual_sent == 0 {
                    0
                } else {
                    let delta = s.backpressure_seen.saturating_sub(backpressure_before);
                    backpressure_before = s.backpressure_seen;
                    delta
                },
                drain: s.drain.clone(),
                ..StepSummary::default()
            }
        })
        .collect()
}

fn write_price(body: &mut Body<'_>, cents: u64) {
    let mut digits = itoa::Buffer::new();
    let whole = digits.format(cents / 100).as_bytes();
    let mut price = [0; 23];
    let n = whole.len();
    price[..n].copy_from_slice(whole);
    price[n] = b'.';
    price[n + 1] = b'0' + ((cents / 10) % 10) as u8;
    price[n + 2] = b'0' + (cents % 10) as u8;
    body.field(44, &price[..n + 3]);
}

#[allow(clippy::too_many_arguments)]
fn encode_new_order_body(
    buf: &mut Body<'_>,
    version: Version,
    cl_ord_id: &str,
    symbol: &str,
    side: u8,
    qty: u64,
    price_cents: u64,
    orders: &super::config::OrderMixConfig,
    customer: &str,
    extra_tags: &[(u32, String)],
    ts: &[u8],
) {
    buf.field(11, cl_ord_id.as_bytes());
    if version == Version::Fix42 {
        buf.field(21, b"1");
    }
    buf.field(55, symbol.as_bytes());
    buf.field(54, &[side]);
    buf.field(60, ts);
    buf.field_u64(38, qty);
    let ord_type = if orders.order_type.trim() == "1" {
        "1"
    } else {
        "2"
    };
    buf.field(40, ord_type.as_bytes());
    if ord_type != "1" {
        write_price(buf, price_cents);
    }
    if !orders.time_in_force.trim().is_empty() {
        buf.field(59, orders.time_in_force.trim().as_bytes());
    }
    let account = orders.account.trim();
    if !account.is_empty() && !extra_tags.iter().any(|(tag, _)| *tag == 1) {
        buf.field(1, account.as_bytes());
    }
    if !customer.is_empty() && !extra_tags.iter().any(|(tag, _)| matches!(*tag, 109 | 453)) {
        if version == Version::Fix42 {
            buf.field(109, customer.as_bytes());
        } else {
            buf.field(453, b"1");
            buf.field(448, customer.as_bytes());
            buf.field(447, b"D");
            buf.field(452, b"3");
        }
    }
    for (tag, val) in extra_tags {
        buf.field(*tag, val.as_bytes());
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_replace_body(
    buf: &mut Body<'_>,
    cl_ord_id: &str,
    orig_cl_ord_id: &str,
    symbol: &str,
    side: u8,
    qty: u64,
    price_cents: u64,
    orders: &super::config::OrderMixConfig,
    ts: &[u8],
) {
    buf.field(11, cl_ord_id.as_bytes());
    buf.field(41, orig_cl_ord_id.as_bytes());
    buf.field(55, symbol.as_bytes());
    buf.field(54, &[side]);
    buf.field(60, ts);
    buf.field_u64(38, qty);
    let ot = if orders.order_type.trim() == "1" {
        "1"
    } else {
        "2"
    };
    buf.field(40, ot.as_bytes());
    if ot != "1" {
        write_price(buf, price_cents);
    }
    let account = orders.account.trim();
    if !account.is_empty() {
        buf.field(1, account.as_bytes());
    }
}

fn encode_cancel_body(
    buf: &mut Body<'_>,
    cl_ord_id: &str,
    orig_cl_ord_id: &str,
    symbol: &str,
    side: u8,
    qty: u64,
    ts: &[u8],
) {
    buf.field(11, cl_ord_id.as_bytes());
    buf.field(41, orig_cl_ord_id.as_bytes());
    buf.field(55, symbol.as_bytes());
    buf.field(54, &[side]);
    buf.field(60, ts);
    buf.field_u64(38, qty);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_never_waits_between_ready_batches() -> Result<()> {
        let now = Instant::now();
        let mut plan = SchedulePlan::from_kind(&ScheduleKind::MaxBurst { count: 100 }, now)?;
        plan.record_sent(0);
        assert_eq!(plan.time_until_next(now), Duration::ZERO);
        Ok(())
    }

    #[test]
    fn dma_rate_includes_the_last_pacing_interval_but_excludes_drain() -> Result<()> {
        let mut plan = SchedulePlan::from_kind(
            &ScheduleKind::CountInDuration {
                count: 2,
                duration_secs: 1.0,
            },
            Instant::now(),
        )?;
        plan.record_sent(0);
        assert_eq!(plan.injection_secs(Duration::from_millis(250)), 0.25);
        plan.record_sent(0);
        assert_eq!(plan.injection_secs(Duration::from_millis(500)), 1.0);
        assert_eq!(plan.injection_secs(Duration::from_millis(1500)), 1.5);
        Ok(())
    }

    #[test]
    fn last_order_starts_drain_even_when_the_inflight_limit_is_full() -> Result<()> {
        let mut plan =
            SchedulePlan::from_kind(&ScheduleKind::MaxBurst { count: 1 }, Instant::now())?;
        plan.record_sent(0);
        assert!(plan.finished);
        Ok(())
    }

    #[test]
    fn fractional_order_rate_keeps_the_requested_duration() -> Result<()> {
        let start = Instant::now();
        let mut plan = SchedulePlan::from_kind(
            &ScheduleKind::CountInDuration {
                count: 3,
                duration_secs: 2.0,
            },
            start,
        )?;
        plan.record_sent(0);
        let half = start + Duration::from_millis(500);
        assert!(plan.next_due(half).is_none());
        assert!(plan.next_due(start + Duration::from_millis(667)).is_some());
        Ok(())
    }

    #[test]
    fn ladder_waits_for_the_next_step_boundary() -> Result<()> {
        let start = Instant::now();
        let mut plan = SchedulePlan::from_kind(
            &ScheduleKind::StepLadder {
                start_rate: 2,
                end_rate: 4,
                step_rate: 2,
                step_secs: 1.0,
                drain_secs: 0.0,
                stop_at_first_fail: false,
            },
            start,
        )?;
        plan.record_sent(0);
        plan.record_sent(0);
        let half = start + Duration::from_millis(500);
        assert!(plan.next_due(half).is_none());
        assert!(plan.time_until_next(half) > Duration::ZERO);
        let due = start + Duration::from_secs(1);
        assert_eq!(
            plan.next_due(due + Duration::from_micros(50)),
            Some((due, 1))
        );
        Ok(())
    }

    #[test]
    fn a_drained_step_starts_only_after_every_initiator_reported_the_last_one() -> Result<()> {
        let schedule = ScheduleKind::StepLadder {
            start_rate: 2,
            end_rate: 4,
            step_rate: 2,
            step_secs: 1.0,
            drain_secs: 5.0,
            stop_at_first_fail: false,
        };
        let config = LoadConfig {
            schedule: schedule.clone(),
            ..LoadConfig::default()
        };
        let gate = super::super::ladder::LadderGate::new(&config, &[1, 2]);
        let start = Instant::now();
        let mut plan = SchedulePlan::from_kind(&schedule, start)?;
        plan.record_sent(0);
        plan.record_sent(0);
        let end = start + Duration::from_secs(1);
        // The send window ended: no more sends, and the window alone sets the step rate.
        assert_eq!(plan.next_due(end + Duration::from_millis(1)), None);
        assert!(matches!(plan.phase, StepPhase::Draining { since, .. } if since == end));
        assert!((plan.steps[0].actual_elapsed_secs - 1.0).abs() < f64::EPSILON);

        plan.phase = StepPhase::Waiting;
        gate.arrive(1, step_summary(&plan, 0), None);
        let later = end + Duration::from_secs(2);
        plan.poll_release(&gate, later);
        assert_eq!((plan.phase, plan.cur_step), (StepPhase::Waiting, 0));
        gate.arrive(2, step_summary(&plan, 0), None);
        plan.poll_release(&gate, later);
        assert_eq!((plan.phase, plan.cur_step), (StepPhase::Sending, 1));
        // Step 2 starts at the release, not at the end of step 1's window.
        assert_eq!(plan.next_due(later), Some((later, 1)));
        Ok(())
    }

    #[test]
    fn dma_drain_checks_the_initiators_own_orders_of_the_zero_based_step() {
        let tracker = std::sync::Mutex::new(DmaTracker::new(8).unwrap());
        {
            let mut t = tracker.lock().unwrap();
            let at = Instant::now();
            // Ladder steps are 1-based in the tracker.
            t.order_sent("L1-run-N1", at, false, Some(2));
            t.order_sent("L2-run-N2", at, false, Some(2));
            t.order_sent("L1-run-N3", at, false, Some(1));
        }
        assert_eq!(dma_in_flight(Some(&tracker), "L1-run-", 1), ["L1-run-N1"]);
        assert_eq!(dma_in_flight(Some(&tracker), "L1-run-", 0), ["L1-run-N3"]);
        assert_eq!(dma_in_flight(None, "L1-run-", 1), Vec::<String>::new());
    }

    #[test]
    fn a_stop_from_the_gate_ends_the_plan_and_drops_the_steps_that_never_ran() -> Result<()> {
        let schedule = ScheduleKind::StepLadder {
            start_rate: 2,
            end_rate: 6,
            step_rate: 2,
            step_secs: 1.0,
            drain_secs: 5.0,
            stop_at_first_fail: true,
        };
        let config = LoadConfig {
            schedule: schedule.clone(),
            sla: crate::load::config::SlaTargets {
                min_sustained_rate_pct: Some(90.0),
                ..Default::default()
            },
            ..LoadConfig::default()
        };
        let gate = super::super::ladder::LadderGate::new(&config, &[1]);
        let start = Instant::now();
        let mut plan = SchedulePlan::from_kind(&schedule, start)?;
        assert_eq!(plan.next_due(start + Duration::from_secs(1)), None);
        plan.phase = StepPhase::Waiting;
        // Step 1 sent nothing, so it misses its rate and fails.
        gate.arrive(1, step_summary(&plan, 0), None);
        plan.poll_release(&gate, start + Duration::from_secs(2));
        assert!(plan.finished && plan.stopped_early);
        assert_eq!(build_step_summaries(&plan).len(), 1);
        // The DMA run rate uses the one step that ran, not the three planned.
        assert!((plan.injection_secs(Duration::from_millis(500)) - 1.0).abs() < f64::EPSILON);
        Ok(())
    }

    #[test]
    fn ladder_steps_keep_their_own_pacing_slips_and_backpressure() -> Result<()> {
        let mut plan = SchedulePlan::from_kind(
            &ScheduleKind::StepLadder {
                start_rate: 10,
                end_rate: 40,
                step_rate: 10,
                step_secs: 1.0,
                drain_secs: 0.0,
                stop_at_first_fail: false,
            },
            Instant::now(),
        )?;
        // Step 1: on time, 2 backpressure events. Step 2: no sends. Step 3: two slips, 3 more events.
        plan.steps[0].actual_elapsed_secs = 0.5;
        plan.steps[2].actual_rejects = 1;
        for (step, drift_us, backpressure) in [
            (0, 0, 1),
            (0, PACING_SLIP_US, 2),
            (2, PACING_SLIP_US + 1, 2),
            (2, 7_000, 5),
            (3, 0, 5),
        ] {
            plan.record_sent(step);
            plan.record_pacing(step, drift_us, backpressure);
        }
        let steps = build_step_summaries(&plan);
        let got: Vec<_> = steps
            .iter()
            .map(|s| (s.pacing_slips, s.max_pacing_drift_us, s.backpressure_events))
            .collect();
        assert_eq!(got, [(0, 0, 2), (0, 0, 0), (2, 7_000, 3), (0, 0, 0)]);
        let counts: Vec<_> = steps
            .iter()
            .map(|s| (s.orders_sent, s.achieved_rate, s.rejects))
            .collect();
        assert_eq!(counts, [(2, 4.0, 0), (0, 0.0, 0), (2, 2.0, 1), (1, 1.0, 0)]);
        Ok(())
    }
}
