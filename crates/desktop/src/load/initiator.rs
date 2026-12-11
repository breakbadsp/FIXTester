//! High-speed open-loop / closed-loop FIX Initiator load generator worker.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use fix_dict::Version;
use fix_session::SequenceNumbers;

use crate::model::now;
use crate::store::SavedProfile;
use crate::{Result, invalid};

use super::config::{InjectionMode, LifecycleTrigger, LoadConfig, ScheduleKind, SideMix};
use super::metrics::{
    SessionStats, StepSummary, TimeSeriesPoint, WorkerHistograms, new_hist, record_us,
};
use super::wire::{
    FastLink, FastRng, connect_nonblocking, extract_tag_bytes, extract_tag_str, format_price_2dp,
    push_tag_bytes, push_tag_str, push_tag_u64,
};

/// Lock-free live counters updated by workers for real-time UI dashboards.
#[derive(Debug, Default)]
pub struct LiveCounters {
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
    pub reject_reasons: BTreeMap<String, u64>,
    pub warmup_orders: u64,
    pub replaces_acked: u64,
    pub cancels_acked: u64,
    pub steady_secs: f64,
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
    total_sent: u64,
    finished: bool,
    is_burst: bool,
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
            total_sent: 0,
            finished: false,
            is_burst,
        })
    }

    fn current_target_rate(&self) -> u64 {
        self.steps.get(self.cur_step).map_or(0, |s| s.rate_per_sec)
    }

    /// Returns `Some((scheduled_time, step_idx))` if the next order is due now.
    fn next_due(&mut self, now: Instant) -> Option<(Instant, usize)> {
        if self.finished {
            return None;
        }
        let multi_step = self.steps.len() > 1;
        while self.cur_step < self.steps.len() {
            let elapsed = now.saturating_duration_since(self.step_start).as_secs_f64();
            let step = &mut self.steps[self.cur_step];
            let time_expired = multi_step && step.step_secs > 0.0 && elapsed >= step.step_secs;
            if self.sent_in_step >= step.target_orders || time_expired {
                step.actual_elapsed_secs = elapsed.max(0.001);
                self.cur_step += 1;
                self.sent_in_step = 0;
                self.step_start = now;
                continue;
            }
            if self.is_burst || step.rate_per_sec == 0 {
                return Some((now, self.cur_step));
            }
            #[allow(clippy::cast_precision_loss)]
            let offset_secs = (self.sent_in_step as f64) / (step.rate_per_sec as f64);
            let scheduled = self.step_start + Duration::from_secs_f64(offset_secs);
            if now >= scheduled {
                return Some((scheduled, self.cur_step));
            }
            return None;
        }
        self.finished = true;
        None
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
        if self.finished || self.is_burst {
            return Duration::from_millis(2);
        }
        let Some(step) = self.steps.get(self.cur_step) else {
            return Duration::from_millis(5);
        };
        if step.rate_per_sec == 0 || self.sent_in_step >= step.target_orders {
            return Duration::ZERO;
        }
        #[allow(clippy::cast_precision_loss)]
        let offset_secs = (self.sent_in_step as f64) / (step.rate_per_sec as f64);
        let scheduled = self.step_start + Duration::from_secs_f64(offset_secs);
        scheduled
            .saturating_duration_since(now)
            .min(Duration::from_millis(5))
    }

    fn record_sent(&mut self, step_idx: usize) {
        self.sent_in_step += 1;
        self.total_sent += 1;
        if let Some(step) = self.steps.get_mut(step_idx) {
            step.actual_sent += 1;
        }
    }
}

struct InitiatorState {
    saved: SavedProfile,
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
    last_sec_tick: Instant,
    run_start: Instant,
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
    config: LoadConfig,
    live: Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> InitiatorOutcome {
    let profile_id = saved.id;
    let profile_name = saved.profile.name.clone();
    match run_initiator_inner(saved, &mut seq, config, live, stop, abort) {
        Ok(outcome) => outcome,
        Err(err) => InitiatorOutcome {
            stats: SessionStats {
                profile_id,
                name: profile_name,
                role: "initiator".into(),
                error: Some(err.to_string()),
                ..SessionStats::default()
            },
            final_seq: seq,
            histograms: None,
            time_series: Vec::new(),
            step_summaries: Vec::new(),
            reject_reasons: BTreeMap::new(),
            warmup_orders: 0,
            replaces_acked: 0,
            cancels_acked: 0,
            steady_secs: 0.0,
        },
    }
}

#[allow(clippy::too_many_lines)]
fn run_initiator_inner(
    saved: SavedProfile,
    seq: &mut SequenceNumbers,
    config: LoadConfig,
    live: Arc<LiveCounters>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<InitiatorOutcome> {
    let symbols = config.symbol_list();
    let extra_tags = config.parsed_additional_tags()?;
    let stream = connect_nonblocking(saved.profile.address, Duration::from_secs(5))?;
    let mut link = FastLink::new(stream, &saved.profile, *seq, config.batching.clone())?;

    // Wait up to 5 seconds for FIX Logon -> Active.
    let logon_deadline = Instant::now() + Duration::from_secs(5);
    while !link.is_active() && !link.is_disconnected() && !abort.load(Ordering::Relaxed) {
        if Instant::now() >= logon_deadline {
            *seq = link.session.sequence_numbers();
            return Err(invalid("Timed out waiting for FIX Logon Active."));
        }
        link.poll_once(Duration::from_millis(10))?;
        if link.read_and_process(|_, _, _| {})? {
            *seq = link.session.sequence_numbers();
            return Err(invalid("Peer closed connection during Logon."));
        }
        link.flush_tx()?;
    }
    *seq = link.session.sequence_numbers();
    if !link.is_active() {
        return Err(invalid("FIX session did not reach Active state."));
    }

    let run_start = Instant::now();
    let warmup_end = run_start + Duration::from_secs_f64(config.warmup_secs.max(0.0));
    let mut plan = SchedulePlan::from_kind(&config.schedule, run_start)?;
    let seed = now().0 ^ saved.id.cast_unsigned().wrapping_mul(0x517c_c1b7);
    let mut st = InitiatorState {
        stats: SessionStats {
            profile_id: saved.id,
            name: saved.profile.name.clone(),
            role: "initiator".into(),
            ..SessionStats::default()
        },
        saved,
        config,
        symbols,
        extra_tags,
        rng: FastRng::new(seed),
        live,
        orders: HashMap::with_capacity(16_384),
        orig_to_root: HashMap::with_capacity(8_192),
        delayed: BinaryHeap::new(),
        hists: WorkerHistograms::new()?,
        sec_hist: new_hist()?,
        time_series: Vec::new(),
        cur_sec_point: TimeSeriesPoint::default(),
        last_sec_tick: run_start,
        run_start,
        warmup_end,
        steady_start: None,
        reject_reasons: BTreeMap::new(),
        warmup_orders: 0,
        replaces_acked: 0,
        cancels_acked: 0,
        id_counter: 0,
        open_count: 0,
    };

    let run_res = run_active_and_drain(&mut link, &mut st, &mut plan, stop, abort);
    plan.finalize_current_step(Instant::now());
    link.send_logout_and_flush();
    *seq = link.session.sequence_numbers();
    run_res?;
    st.flush_second_bucket(plan.current_target_rate(), true);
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
        step_summaries,
        reject_reasons: st.reject_reasons,
        warmup_orders: st.warmup_orders,
        replaces_acked: st.replaces_acked,
        cancels_acked: st.cancels_acked,
        steady_secs,
    })
}

fn run_active_and_drain(
    link: &mut FastLink,
    st: &mut InitiatorState,
    plan: &mut SchedulePlan,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    let mut drain_deadline: Option<Instant> = None;
    while !abort.load(Ordering::Relaxed) && !link.is_disconnected() {
        let now_inst = Instant::now();
        let closed = link.read_and_process(|msg_type, raw, link_ref| {
            st.on_inbound(msg_type, raw, link_ref, plan);
        })?;
        if closed {
            st.stats.disconnects += 1;
            break;
        }

        // Fire any delayed Replace/Cancel timers.
        st.fire_delayed_actions(link, now_inst)?;

        // Inject scheduled New orders unless stopped or finished.
        if !stop.load(Ordering::Relaxed) && !plan.finished {
            let mut sent_batch = 0usize;
            while sent_batch < st.config.batching.batch_size.max(8) {
                if let InjectionMode::ClosedLoop { max_inflight } = st.config.injection
                    && st.open_count >= max_inflight as u64
                {
                    break;
                }
                let Some((scheduled_at, step_idx)) = plan.next_due(Instant::now()) else {
                    break;
                };
                st.send_new_order(link, scheduled_at, step_idx)?;
                plan.record_sent(step_idx);
                sent_batch += 1;
            }
        }

        if link.should_flush_now() {
            link.flush_tx()?;
        }

        if st.last_sec_tick.elapsed() >= Duration::from_secs(1) {
            st.flush_second_bucket(plan.current_target_rate(), false);
        }

        // Check transition into Drain phase.
        if (stop.load(Ordering::Relaxed) || plan.finished) && drain_deadline.is_none() {
            link.flush_tx()?;
            drain_deadline = Some(
                Instant::now() + Duration::from_secs_f64(st.config.drain_timeout_secs.max(0.0)),
            );
        }
        if let Some(deadline) = drain_deadline
            && (st.open_count == 0 || Instant::now() >= deadline)
        {
            break;
        }

        let wait = if drain_deadline.is_some() {
            Duration::from_millis(5)
        } else {
            plan.time_until_next(Instant::now())
        };
        link.poll_once(wait)?;
    }
    Ok(())
}

impl InitiatorState {
    fn next_cl_ord_id(&mut self, prefix: &str) -> String {
        self.id_counter += 1;
        format!("L{}-{prefix}{}", self.saved.id, self.id_counter)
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

        let mut body = std::mem::take(&mut link.body_scratch);
        body.clear();
        encode_new_order_body(
            &mut body,
            self.saved.profile.version,
            &cl_ord_id,
            &symbol,
            side,
            qty,
            price_cents,
            &self.config.orders,
            &self.extra_tags,
            link.ts_cache.format(now()),
        );
        let res = link.queue_app_frame(b"D", &body);
        link.body_scratch = body;
        res?;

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

        let mut body = std::mem::take(&mut link.body_scratch);
        body.clear();
        encode_replace_body(
            &mut body,
            &rep_id,
            &orig_cl_id,
            &symbol,
            side,
            new_qty,
            new_px,
            &self.config.orders.order_type,
            link.ts_cache.format(now()),
        );
        let res = link.queue_app_frame(b"G", &body);
        link.body_scratch = body;
        res?;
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

        let mut body = std::mem::take(&mut link.body_scratch);
        body.clear();
        encode_cancel_body(
            &mut body,
            &cxl_id,
            &orig_cl_id,
            &symbol,
            side,
            qty,
            link.ts_cache.format(now()),
        );
        let res = link.queue_app_frame(b"F", &body);
        link.body_scratch = body;
        res?;
        self.stats.cancels += 1;
        self.cur_sec_point.tx_cancels += 1;
        self.live.cancels_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn on_inbound(
        &mut self,
        msg_type: &[u8],
        raw: &[u8],
        link: &mut FastLink,
        plan: &mut SchedulePlan,
    ) {
        let recv_at = Instant::now();
        if msg_type == b"8" {
            self.on_exec_report(raw, recv_at, link, plan);
        } else if msg_type == b"9" || msg_type == b"j" || msg_type == b"3" {
            self.stats.rejects += 1;
            self.cur_sec_point.rx_rejects += 1;
            self.live.rejected.fetch_add(1, Ordering::Relaxed);
            let reason = extract_tag_str(raw, 58)
                .unwrap_or("Session/Business/Cancel Reject")
                .to_owned();
            *self.reject_reasons.entry(reason).or_insert(0) += 1;
        }
    }

    #[allow(clippy::too_many_lines)]
    fn on_exec_report(
        &mut self,
        raw: &[u8],
        recv_at: Instant,
        link: &mut FastLink,
        plan: &mut SchedulePlan,
    ) {
        let cl_id = extract_tag_str(raw, 11).unwrap_or_default();
        let orig_id = extract_tag_str(raw, 41).unwrap_or_default();
        let root_key = if self.orders.contains_key(cl_id) {
            cl_id.to_owned()
        } else if let Some(r) = self.orig_to_root.get(cl_id) {
            r.clone()
        } else if self.orders.contains_key(orig_id) {
            orig_id.to_owned()
        } else if let Some(r) = self.orig_to_root.get(orig_id) {
            r.clone()
        } else {
            return;
        };

        let exec_type = extract_tag_bytes(raw, 150).unwrap_or_default();
        let ord_status = extract_tag_bytes(raw, 39).unwrap_or_default();
        let mut trigger_replace = false;
        let mut trigger_cancel = false;
        let mut became_terminal = false;

        if let Some(order) = self.orders.get_mut(&root_key) {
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
                if !order.warmup {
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
                let reason = extract_tag_str(raw, 58)
                    .unwrap_or("Order Rejected (39=8)")
                    .to_owned();
                *self.reject_reasons.entry(reason).or_insert(0) += 1;
                mark_terminal(order, &mut self.open_count, &self.live);
                became_terminal = true;
            } else if matches!(ord_status, b"1" | b"2") || matches!(exec_type, b"1" | b"2" | b"F") {
                if !order.first_fill_seen {
                    order.first_fill_seen = true;
                    if !order.warmup {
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
                    if !order.warmup {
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
            if let Some(evicted) = self.orders.remove(&root_key) {
                if let Some(rep_id) = evicted.replace_cl_ord_id {
                    self.orig_to_root.remove(&rep_id);
                }
                if let Some(cxl_id) = evicted.cancel_cl_ord_id {
                    self.orig_to_root.remove(&cxl_id);
                }
            }
            return;
        }

        if trigger_replace {
            let _ = self.try_send_replace(link, &root_key);
        }
        if trigger_cancel {
            let _ = self.try_send_cancel(link, &root_key);
        }
    }

    fn flush_second_bucket(&mut self, target_rate: u64, force: bool) {
        if !force && self.last_sec_tick.elapsed() < Duration::from_secs(1) {
            return;
        }
        let sec = self.run_start.elapsed().as_secs();
        let mut pt = std::mem::take(&mut self.cur_sec_point);
        pt.second = sec;
        pt.inflight = self.open_count;
        pt.target_rate = target_rate;
        if !self.sec_hist.is_empty() {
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
        self.last_sec_tick = Instant::now();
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

#[allow(clippy::too_many_arguments)]
fn encode_new_order_body(
    buf: &mut Vec<u8>,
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
    push_tag_str(buf, 11, cl_ord_id);
    if version == Version::Fix42 {
        push_tag_str(buf, 21, "1");
    }
    push_tag_str(buf, 55, symbol);
    push_tag_bytes(buf, 54, &[side]);
    push_tag_bytes(buf, 60, ts);
    push_tag_u64(buf, 38, qty);
    let ord_type = if orders.order_type.trim() == "1" {
        "1"
    } else {
        "2"
    };
    push_tag_str(buf, 40, ord_type);
    if ord_type != "1" {
        buf.extend_from_slice(b"44=");
        format_price_2dp(buf, price_cents);
        buf.push(1);
    }
    if !orders.time_in_force.trim().is_empty() {
        push_tag_str(buf, 59, orders.time_in_force.trim());
    }
    if !orders.customer.trim().is_empty() {
        if version == Version::Fix42 {
            push_tag_str(buf, 109, orders.customer.trim());
        } else {
            push_tag_str(buf, 453, "1");
            push_tag_str(buf, 448, orders.customer.trim());
            push_tag_str(buf, 447, "D");
            push_tag_str(buf, 452, "3");
        }
    }
    for (tag, val) in extra_tags {
        push_tag_str(buf, *tag, val);
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_replace_body(
    buf: &mut Vec<u8>,
    cl_ord_id: &str,
    orig_cl_ord_id: &str,
    symbol: &str,
    side: u8,
    qty: u64,
    price_cents: u64,
    order_type: &str,
    ts: &[u8],
) {
    push_tag_str(buf, 11, cl_ord_id);
    push_tag_str(buf, 41, orig_cl_ord_id);
    push_tag_str(buf, 55, symbol);
    push_tag_bytes(buf, 54, &[side]);
    push_tag_bytes(buf, 60, ts);
    push_tag_u64(buf, 38, qty);
    let ot = if order_type.trim() == "1" { "1" } else { "2" };
    push_tag_str(buf, 40, ot);
    if ot != "1" {
        buf.extend_from_slice(b"44=");
        format_price_2dp(buf, price_cents);
        buf.push(1);
    }
}

fn encode_cancel_body(
    buf: &mut Vec<u8>,
    cl_ord_id: &str,
    orig_cl_ord_id: &str,
    symbol: &str,
    side: u8,
    qty: u64,
    ts: &[u8],
) {
    push_tag_str(buf, 11, cl_ord_id);
    push_tag_str(buf, 41, orig_cl_ord_id);
    push_tag_str(buf, 55, symbol);
    push_tag_bytes(buf, 54, &[side]);
    push_tag_bytes(buf, 60, ts);
    push_tag_u64(buf, 38, qty);
}
