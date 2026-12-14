//! High-speed open-loop / closed-loop FIX Initiator load generator worker.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use fix_codec::Body;
use fix_dict::Version;
use fix_session::SequenceNumbers;

use crate::model::now;
use crate::store::SavedProfile;
use crate::{Result, invalid};

use super::config::{InjectionMode, LifecycleTrigger, LoadConfig, ScheduleKind, SideMix};
use super::dma::{DmaTracker, ReplyKind};
use super::metrics::{
    SessionStats, StepSummary, TimeSeriesPoint, WorkerHistograms, new_hist, record_us,
};
use super::wire::{FastLink, FastRng, Receiver, connect_nonblocking, tag_str};

/// Lock-free live counters updated by workers for real-time UI dashboards.
#[derive(Debug, Default)]
pub struct LiveCounters {
    pub(super) dma: Option<std::sync::Mutex<DmaTracker>>,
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
    pub inflight: AtomicU64,
    pub latest_p50_us: AtomicU64,
    pub latest_p99_us: AtomicU64,
    pub latest_p99_9_us: AtomicU64,
}

#[derive(Debug)]
pub struct InitiatorOutcome {
    pub stats: SessionStats,
    pub final_seq: SequenceNumbers,
    pub histograms: Option<WorkerHistograms>,
    pub time_series: Vec<TimeSeriesPoint>,
    pub step_summaries: Vec<StepSummary>,
    pub(super) step_ack_us: Vec<super::measurements::Bins>,
    pub reject_reasons: BTreeMap<String, u64>,
    pub warmup_orders: u64,
    pub replaces_acked: u64,
    pub cancels_acked: u64,
    pub steady_secs: f64,
    pub injection_secs: f64,
    pub open_acked: u64,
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
}

struct RateStep {
    rate_per_sec: u64,
    target_orders: u64,
    step_secs: f64,
    actual_elapsed_secs: f64,
    hist: hdrhistogram::Histogram<u64>,
    actual_sent: u64,
    actual_rejects: u64,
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
        match *kind {
            ScheduleKind::CountInDuration {
                count,
                duration_secs,
            } => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rate = ((count as f64) / duration_secs.max(0.01)).round().max(1.0) as u64;
                steps.push(RateStep {
                    rate_per_sec: rate,
                    target_orders: count,
                    step_secs: duration_secs,
                    actual_elapsed_secs: 0.0,
                    hist: new_hist()?,
                    actual_sent: 0,
                    actual_rejects: 0,
                });
            }
            ScheduleKind::TargetRate {
                rate_per_sec,
                duration_secs,
            } => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let target_orders = ((rate_per_sec as f64) * duration_secs).round().max(1.0) as u64;
                steps.push(RateStep {
                    rate_per_sec,
                    target_orders,
                    step_secs: duration_secs,
                    actual_elapsed_secs: 0.0,
                    hist: new_hist()?,
                    actual_sent: 0,
                    actual_rejects: 0,
                });
            }
            ScheduleKind::StepLadder {
                start_rate,
                end_rate,
                step_rate,
                step_secs,
            } => {
                let mut r = start_rate;
                let inc = step_rate.max(1);
                while r <= end_rate && steps.len() < 256 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let target_orders = ((r as f64) * step_secs).round().max(1.0) as u64;
                    steps.push(RateStep {
                        rate_per_sec: r,
                        target_orders,
                        step_secs,
                        actual_elapsed_secs: 0.0,
                        hist: new_hist()?,
                        actual_sent: 0,
                        actual_rejects: 0,
                    });
                    match r.checked_add(inc) {
                        Some(next) if next > r => r = next,
                        _ => break,
                    }
                }
            }
            ScheduleKind::MaxBurst { count } => {
                is_burst = true;
                steps.push(RateStep {
                    rate_per_sec: 0,
                    target_orders: count,
                    step_secs: 0.0,
                    actual_elapsed_secs: 0.0,
                    hist: new_hist()?,
                    actual_sent: 0,
                    actual_rejects: 0,
                });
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
        while let Some(step) = self.steps.get(self.cur_step) {
            let elapsed = now.saturating_duration_since(self.step_start).as_secs_f64();
            let ladder = self.steps.len() > 1;
            if ladder && elapsed >= step.step_secs {
                self.step_start += Duration::from_secs_f64(step.step_secs);
                self.steps[self.cur_step].actual_elapsed_secs = step.step_secs;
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
            elapsed
                .as_secs_f64()
                .max(self.steps.iter().map(|s| s.step_secs).sum())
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

    fn record_sent(&mut self, step_idx: usize) {
        self.sent_in_step += 1;
        if let Some(step) = self.steps.get_mut(step_idx) {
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
    extra_tags: Vec<(u32, String)>,
    rng: FastRng,
    live: Arc<LiveCounters>,
    orders: HashMap<String, LiveOrder>,
    orig_to_root: HashMap<String, String>,
    delayed: BinaryHeap<Reverse<(Instant, ScheduledAction)>>,
    hists: WorkerHistograms,
    sec_hist: hdrhistogram::Histogram<u64>,
    time_series: Vec<TimeSeriesPoint>,
    cur_sec_point: TimeSeriesPoint,
    run_start: Instant,
    injection_secs: Option<f64>,
    warmup_end: Instant,
    steady_start: Option<Instant>,
    reject_reasons: BTreeMap<String, u64>,
    stats: SessionStats,
    warmup_orders: u64,
    replaces_acked: u64,
    cancels_acked: u64,
    id_counter: u64,
    open_count: u64,
}

#[allow(clippy::too_many_lines)]
pub fn run_initiator_worker(
    saved: SavedProfile,
    mut seq: SequenceNumbers,
    run_tag: &str,
    config: LoadConfig,
    live: Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> InitiatorOutcome {
    let stats = SessionStats::for_profile(&saved);
    match run_initiator_inner(saved, &mut seq, run_tag, config, live, stop, abort) {
        Ok(outcome) => outcome,
        Err(err) => InitiatorOutcome {
            stats: SessionStats {
                error: Some(err.to_string()),
                ..stats
            },
            final_seq: seq,
            histograms: None,
            time_series: Vec::new(),
            step_summaries: Vec::new(),
            step_ack_us: Vec::new(),
            reject_reasons: BTreeMap::new(),
            warmup_orders: 0,
            replaces_acked: 0,
            cancels_acked: 0,
            steady_secs: 0.0,
            injection_secs: 0.0,
            open_acked: 0,
        },
    }
}

#[allow(clippy::too_many_lines)]
fn run_initiator_inner(
    saved: SavedProfile,
    seq: &mut SequenceNumbers,
    run_tag: &str,
    config: LoadConfig,
    live: Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<InitiatorOutcome> {
    let symbols = config.symbol_list();
    let extra_tags = config.parsed_additional_tags()?;
    let stream = connect_nonblocking(saved.profile.address, Duration::from_secs(5))?;
    let mut link = FastLink::new(stream, &saved.profile, *seq, config.batching.clone())?;

    let mut receiver = Receiver::new();
    // Wait up to 5 seconds for FIX Logon -> Active.
    let logon_deadline = Instant::now() + Duration::from_secs(5);
    while !link.is_active() && !link.is_disconnected() && !abort.load(Ordering::Relaxed) {
        if Instant::now() >= logon_deadline {
            *seq = link.session.sequence_numbers();
            return Err(invalid("Timed out waiting for FIX Logon Active."));
        }
        link.poll_once(Duration::from_millis(10))?;
        if receiver.read_and_process(&mut link, |_, _, _| Ok(()))? {
            *seq = link.session.sequence_numbers();
            return Err(invalid("Peer closed connection during Logon."));
        }
        link.flush_tx()?;
    }
    *seq = link.session.sequence_numbers();
    if !link.is_active() {
        return Err(invalid("FIX session did not reach Active state."));
    }

    let orders = HashMap::with_capacity(16_384);
    let orig_to_root = HashMap::with_capacity(8_192);
    let hists = WorkerHistograms::new()?;
    let sec_hist = new_hist()?;
    let mut plan = SchedulePlan::from_kind(&config.schedule, Instant::now())?;
    let run_start = Instant::now();
    if let Some(dma) = &live.dma {
        dma.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .start(run_start, config.dma_pending_new)?;
    }
    plan.step_start = run_start;
    let warmup_end = run_start + Duration::from_secs_f64(config.warmup_secs.max(0.0));
    let tag_mix = run_tag
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(0x0100_0193) ^ u64::from(b));
    let seed = now().0 ^ saved.id.cast_unsigned().wrapping_mul(0x517c_c1b7) ^ tag_mix;
    let cl_id_prefix = format!("L{}-{run_tag}-", saved.id);
    let mut st = InitiatorState {
        stats: SessionStats::for_profile(&saved),
        saved,
        cl_id_prefix,
        config,
        symbols,
        extra_tags,
        rng: FastRng::new(seed),
        live,
        orders,
        orig_to_root,
        delayed: BinaryHeap::new(),
        hists,
        sec_hist,
        time_series: Vec::new(),
        cur_sec_point: TimeSeriesPoint::default(),
        run_start,
        injection_secs: None,
        warmup_end,
        steady_start: None,
        reject_reasons: BTreeMap::new(),
        warmup_orders: 0,
        replaces_acked: 0,
        cancels_acked: 0,
        id_counter: 0,
        open_count: 0,
    };

    let run_res = run_active_and_drain(&mut receiver, &mut link, &mut st, &mut plan, stop, abort);
    plan.finalize_current_step(Instant::now());
    link.logout_and_wait(&mut receiver, abort);
    *seq = link.session.sequence_numbers();
    st.stats.error = run_res.err().map(|err| err.to_string());
    st.flush_second_bucket(plan.current_target_rate());
    st.stats.tx_msgs = link.tx_msgs;
    st.stats.rx_msgs = link.rx_msgs;
    st.stats.backpressure_events = link.backpressure_events;
    st.stats.max_write_stall_us = link.max_write_stall_us;
    st.stats.seq_gaps = link.seq_gaps;
    st.stats.unacked = st.open_count;

    let step_summaries = build_step_summaries(&plan);
    let steady_secs = st.steady_start.map_or(0.0, |s| s.elapsed().as_secs_f64());

    Ok(InitiatorOutcome {
        stats: st.stats,
        final_seq: *seq,
        histograms: Some(st.hists),
        time_series: st.time_series,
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
        steady_secs,
        injection_secs: st
            .injection_secs
            .unwrap_or_else(|| run_start.elapsed().as_secs_f64()),
        open_acked: st.orders.values().filter(|o| o.acked).count() as u64,
    })
}

fn run_active_and_drain(
    receiver: &mut Receiver,
    link: &mut FastLink,
    st: &mut InitiatorState,
    plan: &mut SchedulePlan,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    let mut drain_deadline: Option<Instant> = None;
    while !abort.load(Ordering::Relaxed) && !link.is_disconnected() {
        let second = st.run_start.elapsed().as_secs();
        if second != st.cur_sec_point.second {
            st.flush_second_bucket(plan.current_target_rate());
            st.cur_sec_point.second = second;
        }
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
                st.send_new_order(link, scheduled_at, step_idx)?;
                plan.record_sent(step_idx);
                sent_batch += 1;
            }
        }

        if link.should_flush_now() {
            link.flush_tx()?;
        }

        // Check transition into Drain phase.
        if (stop.load(Ordering::Relaxed) || plan.finished) && drain_deadline.is_none() {
            link.flush_tx()?;
            st.injection_secs = Some(plan.injection_secs(st.run_start.elapsed()));
            plan.finalize_current_step(Instant::now());
            drain_deadline = Some(
                Instant::now() + Duration::from_secs_f64(st.config.drain_timeout_secs.max(0.0)),
            );
        }
        if let Some(deadline) = drain_deadline
            && (st.open_count == 0 || Instant::now() >= deadline)
        {
            break;
        }

        let now = Instant::now();
        let mut wait = if let Some(deadline) = drain_deadline {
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
    ) -> Result<()> {
        let sent_at = Instant::now();
        let drift_us = u64::try_from(sent_at.saturating_duration_since(scheduled_at).as_micros())
            .unwrap_or(u64::MAX);
        if drift_us > 1_000 {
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

        if let Some(dma) = &self.live.dma {
            dma.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .order_sent(
                    &cl_ord_id,
                    sent_at,
                    warmup,
                    matches!(self.config.schedule, ScheduleKind::StepLadder { .. })
                        .then_some(step_idx as u64 + 1),
                );
        }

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
        self.cur_sec_point.tx_orders += 1;
        self.open_count += 1;
        self.live.orders_sent.fetch_add(1, Ordering::Relaxed);
        self.live.inflight.fetch_add(1, Ordering::Relaxed);
        Ok(())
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
        order.replace_sent_at = Some(Instant::now());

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
                &self.config.orders.order_type,
                ts,
            );
        })?;
        self.stats.replaces += 1;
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
        order.cancel_sent_at = Some(Instant::now());

        let cxl_id = self.next_cl_ord_id("C");
        if let Some(o) = self.orders.get_mut(root_id) {
            o.cancel_cl_ord_id = Some(cxl_id.clone());
        }
        self.orig_to_root.insert(cxl_id.clone(), root_id.to_owned());

        link.queue_app_frame(b"F", |body, ts| {
            encode_cancel_body(body, &cxl_id, &orig_cl_id, &symbol, side, qty, ts);
        })?;
        self.stats.cancels += 1;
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
        if msg_type == b"8" {
            self.on_exec_report(fields, recv_at, link, plan)?;
        } else if msg_type == b"9" || msg_type == b"j" || msg_type == b"3" {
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
        let timed = if let Some(dma) = &self.live.dma {
            let mut tracker = dma
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if exec_type == b"A" || (exec_type.is_empty() && ord_status == b"A") {
                tracker.pending_new(cl_id, recv_at);
                return Ok(());
            }
            let kind = ReplyKind::from_report(exec_type, ord_status);
            tracker.response_received(
                cl_id,
                tag_str(fields, 17).unwrap_or_default(),
                kind,
                recv_at,
                matches!(ord_status, b"2" | b"4" | b"8"),
            )
        } else {
            true
        };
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

        if let Some(order) = self.orders.get_mut(root_key.as_ref()) {
            let svc_us =
                u64::try_from(recv_at.saturating_duration_since(order.sent_at).as_micros())
                    .unwrap_or(u64::MAX);
            let corr_us = u64::try_from(
                recv_at
                    .saturating_duration_since(order.scheduled_at)
                    .as_micros(),
            )
            .unwrap_or(u64::MAX);

            if (exec_type == b"0" || ord_status == b"0") && !order.acked {
                order.acked = true;
                self.stats.acks += 1;
                self.cur_sec_point.rx_acks += 1;
                self.live.acked.fetch_add(1, Ordering::Relaxed);
                if timed && !order.warmup {
                    record_us(&mut self.hists.ack_service, svc_us);
                    record_us(&mut self.hists.ack_corrected, corr_us);
                    record_us(&mut self.sec_hist, svc_us);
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
                    let us = u64::try_from(recv_at.saturating_duration_since(rep_t).as_micros())
                        .unwrap_or(u64::MAX);
                    record_us(&mut self.hists.replace_ack, us);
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
                    let us = u64::try_from(recv_at.saturating_duration_since(cxl_t).as_micros())
                        .unwrap_or(u64::MAX);
                    record_us(&mut self.hists.cancel_ack, us);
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
                *self.reject_reasons.entry(reason).or_insert(0) += 1;
                mark_terminal(order, &mut self.open_count, &self.live);
                became_terminal = true;
            } else if matches!(ord_status, b"1" | b"2") || matches!(exec_type, b"1" | b"2" | b"F") {
                if !order.first_fill_seen {
                    order.first_fill_seen = true;
                    if timed && !order.warmup {
                        record_us(&mut self.hists.first_fill, svc_us);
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
                    if timed && !order.warmup {
                        record_us(&mut self.hists.full_fill, svc_us);
                    }
                    mark_terminal(order, &mut self.open_count, &self.live);
                    became_terminal = true;
                } else {
                    self.stats.partial_fills += 1;
                    self.cur_sec_point.rx_fills += 1;
                    self.live.partial_fills.fetch_add(1, Ordering::Relaxed);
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

    fn flush_second_bucket(&mut self, target_rate: u64) {
        let mut pt = std::mem::take(&mut self.cur_sec_point);
        pt.inflight = self.open_count;
        pt.target_rate = target_rate;
        if !self.sec_hist.is_empty() {
            pt.timed_acks = self.sec_hist.len();
            pt.p50_us = self.sec_hist.value_at_quantile(0.50);
            pt.p99_us = self.sec_hist.value_at_quantile(0.99);
            pt.p99_9_us = self.sec_hist.value_at_quantile(0.999);
            self.live.latest_p50_us.store(pt.p50_us, Ordering::Relaxed);
            self.live.latest_p99_us.store(pt.p99_us, Ordering::Relaxed);
            self.live
                .latest_p99_9_us
                .store(pt.p99_9_us, Ordering::Relaxed);
            self.sec_hist.reset();
        }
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

fn build_step_summaries(plan: &SchedulePlan) -> Vec<StepSummary> {
    if plan.steps.len() <= 1 {
        return Vec::new();
    }
    plan.steps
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
    if !orders.customer.trim().is_empty() {
        if version == Version::Fix42 {
            buf.field(109, orders.customer.trim().as_bytes());
        } else {
            buf.field(453, b"1");
            buf.field(448, orders.customer.trim().as_bytes());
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
    order_type: &str,
    ts: &[u8],
) {
    buf.field(11, cl_ord_id.as_bytes());
    buf.field(41, orig_cl_ord_id.as_bytes());
    buf.field(55, symbol.as_bytes());
    buf.field(54, &[side]);
    buf.field(60, ts);
    buf.field_u64(38, qty);
    let ot = if order_type.trim() == "1" { "1" } else { "2" };
    buf.field(40, ot.as_bytes());
    if ot != "1" {
        write_price(buf, price_cents);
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
}
