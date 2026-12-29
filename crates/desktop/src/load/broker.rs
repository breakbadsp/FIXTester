//! High-speed non-blocking FIX Fast-Broker (Acceptor) simulator for OMS load testing.
//!
//! Supports 100k+ concurrent in-memory orders, immediate or delayed (timer-wheel)
//! Ack → N Partial Fills → Full Fill pipelines, Replace/Cancel policies, and Reject injection
//! with zero per-message SQLite overhead.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io::ErrorKind;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use fix_dict::Version;
use fix_session::SequenceNumbers;
use mio::net::TcpListener;
use mio::{Events, Interest, Poll, Token};

use crate::Result;
use crate::model::now;
use crate::store::{SavedProfile, Store};

use super::config::{
    BatchingConfig, BrokerCancelPolicy, BrokerReplacePolicy, FastBrokerConfig, PartialSplit,
};
use super::dma::{OrderSignature, ReplyKind};
use super::initiator::LiveCounters;
use super::metrics::SessionStats;
use super::wire::{FastLink, FastRng, Receiver, tag_str};
use super::{BrokerReadiness, LoadSessionSnapshot};

const LISTEN_TOKEN: Token = Token(0);

#[derive(Debug)]
pub struct BrokerOutcome {
    pub stats: SessionStats,
    pub final_seq: SequenceNumbers,
    pub first_order_at: Option<Instant>,
    pub last_reply_at: Option<Instant>,
}

#[derive(Debug)]
pub struct BrokerRunJob {
    pub run_tag: String,
    pub broker_cfg: FastBrokerConfig,
    pub batching: BatchingConfig,
    pub live: Arc<LiveCounters>,
    pub paired_with_initiators: bool,
    pub stop: Arc<AtomicBool>,
    pub abort: Arc<AtomicBool>,
    pub started_tx: mpsc::Sender<()>,
    pub done_tx: mpsc::Sender<BrokerOutcome>,
}

#[derive(Debug)]
pub enum BrokerCommand {
    StartRun(BrokerRunJob),
}

#[derive(Debug)]
struct BrokerOrder {
    order_id: String,
    cl_ord_id: String,
    symbol: String,
    side: String,
    qty: u64,
    cum_qty: u64,
    price: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PlannedReply {
    Ack {
        uid: u64,
    },
    Fill {
        uid: u64,
        fill_qty: u64,
        is_final: bool,
    },
    Reject {
        uid: u64,
    },
}

struct BrokerOutput {
    exec_prefix: String,
    exec_seq: u64,
    live: Arc<LiveCounters>,
    last_reply_at: Option<Instant>,
}

struct BrokerEngine {
    output: BrokerOutput,
    order_id_prefix: String,
    cfg: FastBrokerConfig,
    rng: FastRng,
    orders: HashMap<u64, BrokerOrder>,
    cl_to_uid: HashMap<String, u64>,
    timers: BinaryHeap<Reverse<(Instant, PlannedReply)>>,
    stats: SessionStats,
    order_seq: u64,
    first_order_at: Option<Instant>,
}

#[allow(clippy::too_many_arguments)]
pub fn run_broker_worker(
    saved: &SavedProfile,
    mut seq: SequenceNumbers,
    auto_match: bool,
    run_tag: &str,
    broker_cfg: FastBrokerConfig,
    batching: &BatchingConfig,
    live: Arc<LiveCounters>,
    ready: &std::sync::mpsc::Sender<mio::Waker>,
    readiness: Option<&BrokerReadiness>,
    paired_with_initiators: bool,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> BrokerOutcome {
    match run_broker_inner(
        saved,
        &mut seq,
        auto_match,
        run_tag,
        broker_cfg,
        batching,
        live,
        ready,
        readiness,
        paired_with_initiators,
        stop,
        abort,
    ) {
        Ok(outcome) => outcome,
        Err(err) => BrokerOutcome {
            stats: SessionStats {
                error: Some(err.to_string()),
                ..SessionStats::for_profile(saved)
            },
            final_seq: seq,
            first_order_at: None,
            last_reply_at: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn run_broker_inner(
    saved: &SavedProfile,
    seq: &mut SequenceNumbers,
    auto_match: bool,
    run_tag: &str,
    broker_cfg: FastBrokerConfig,
    batching: &BatchingConfig,
    live: Arc<LiveCounters>,
    ready: &std::sync::mpsc::Sender<mio::Waker>,
    readiness: Option<&BrokerReadiness>,
    paired_with_initiators: bool,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<BrokerOutcome> {
    let mut listener = TcpListener::bind(saved.profile.address)?;
    let mut listen_poll = Poll::new()?;
    let mut listen_events = Events::with_capacity(8);
    listen_poll
        .registry()
        .register(&mut listener, LISTEN_TOKEN, Interest::READABLE)?;
    let _ = ready.send(mio::Waker::new(listen_poll.registry(), Token(1))?);

    let mut engine = BrokerEngine::new(saved, run_tag, broker_cfg, live);

    while !stop.load(Ordering::Relaxed) && !abort.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let mut link = FastLink::new_with_auto_match(
                    stream,
                    &saved.profile,
                    *seq,
                    batching.clone(),
                    auto_match,
                )?;
                let conn_res = serve_connection(
                    &mut link,
                    &mut engine,
                    saved,
                    readiness,
                    paired_with_initiators,
                    stop,
                    abort,
                );
                if let Some(r) = readiness {
                    r.set_active(saved.id, false);
                }
                *seq = link.session.sequence_numbers();
                engine.stats.tx_msgs += link.tx_msgs;
                engine.stats.rx_msgs += link.rx_msgs;
                engine.stats.backpressure_events += link.backpressure_events;
                engine.stats.max_write_stall_us =
                    engine.stats.max_write_stall_us.max(link.max_write_stall_us);
                engine.stats.seq_gaps += link.seq_gaps;
                engine.orders.clear();
                engine.cl_to_uid.clear();
                engine.timers.clear();
                if let Err(err) = conn_res {
                    engine.stats.error = Some(err.to_string());
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let _ = listen_poll.poll(&mut listen_events, Some(Duration::from_millis(15)));
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(BrokerOutcome {
        stats: engine.stats,
        final_seq: *seq,
        first_order_at: engine.first_order_at,
        last_reply_at: engine.output.last_reply_at,
    })
}

/// Persistent Fast-Broker worker that keeps its TCP listener and active FIX session alive
/// across multiple benchmark and smoke-test runs without logging out between runs.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn run_persistent_broker_loop(
    saved: &SavedProfile,
    mut seq: SequenceNumbers,
    auto_match: bool,
    open_store: impl FnOnce() -> Result<Store>,
    ready_tx: &mpsc::Sender<Result<()>>,
    cmd_rx: &mpsc::Receiver<BrokerCommand>,
    state: &Arc<Mutex<LoadSessionSnapshot>>,
    shutdown: &Arc<AtomicBool>,
) {
    let mut listener = match TcpListener::bind(saved.profile.address) {
        Ok(l) => {
            let _ = ready_tx.send(Ok(()));
            l
        }
        Err(err) => {
            update_broker_state(state, "Error", false, seq, Some(err.to_string()));
            let _ = ready_tx.send(Err(err.into()));
            return;
        }
    };
    let Ok(mut listen_poll) = Poll::new() else {
        update_broker_state(
            state,
            "Error",
            false,
            seq,
            Some("Failed to create poll".into()),
        );
        return;
    };
    let mut listen_events = Events::with_capacity(8);
    if let Err(err) =
        listen_poll
            .registry()
            .register(&mut listener, LISTEN_TOKEN, Interest::READABLE)
    {
        update_broker_state(state, "Error", false, seq, Some(err.to_string()));
        return;
    }

    let idle_batching = BatchingConfig {
        batch_size: 1,
        busy_poll: false,
        flush_interval_us: 0,
        ..BatchingConfig::default()
    };
    let mut link: Option<FastLink> = None;
    let mut receiver = Receiver::new(saved.profile.dialect());
    update_broker_state(state, "Listening", false, seq, None);

    while !shutdown.load(Ordering::Relaxed) {
        // Process any queued run command.
        if let Ok(BrokerCommand::StartRun(job)) = cmd_rx.try_recv() {
            let outcome = if let Some(ref mut active_link) = link
                && active_link.is_active()
                && !active_link.is_disconnected()
            {
                active_link.set_batching(job.batching.clone());
                active_link.reset_run_stats();
                let mut engine = BrokerEngine::new(saved, &job.run_tag, job.broker_cfg, job.live);
                let _ = job.started_tx.send(());
                let res = serve_connection_run(
                    active_link,
                    &mut receiver,
                    &mut engine,
                    job.paired_with_initiators,
                    &job.stop,
                    &job.abort,
                    shutdown,
                );
                seq = active_link.session.sequence_numbers();
                engine.stats.tx_msgs = active_link.tx_msgs;
                engine.stats.rx_msgs = active_link.rx_msgs;
                engine.stats.backpressure_events = active_link.backpressure_events;
                engine.stats.max_write_stall_us = active_link.max_write_stall_us;
                engine.stats.seq_gaps = active_link.seq_gaps;
                active_link.set_batching(idle_batching.clone());
                match res {
                    Ok(true) => {
                        engine.stats.disconnects += 1;
                        engine.stats.error = Some("Peer closed connection during run.".into());
                        link = None;
                        receiver = Receiver::new(saved.profile.dialect());
                        update_broker_state(state, "Listening", false, seq, None);
                    }
                    Ok(false) => {
                        update_broker_state(
                            state,
                            if active_link.is_active() {
                                "Active"
                            } else {
                                "Logon"
                            },
                            active_link.is_active(),
                            seq,
                            None,
                        );
                    }
                    Err(err) => {
                        engine.stats.error = Some(err.to_string());
                        link = None;
                        receiver = Receiver::new(saved.profile.dialect());
                        update_broker_state(state, "Listening", false, seq, Some(err.to_string()));
                    }
                }
                BrokerOutcome {
                    stats: engine.stats,
                    final_seq: seq,
                    first_order_at: engine.first_order_at,
                    last_reply_at: engine.output.last_reply_at,
                }
            } else {
                let _ = job.started_tx.send(());
                BrokerOutcome {
                    stats: SessionStats {
                        error: Some(format!(
                            "Broker '{}' ({}) is not Active (no connected peer).",
                            saved.profile.name, saved.profile.address
                        )),
                        ..SessionStats::for_profile(saved)
                    },
                    final_seq: seq,
                    first_order_at: None,
                    last_reply_at: None,
                }
            };
            let _ = job.done_tx.send(outcome);
            continue;
        }

        if let Some(ref mut active_link) = link {
            match receiver.read_and_process(active_link, |_, _, _| Ok(())) {
                Ok(true) => {
                    seq = active_link.session.sequence_numbers();
                    link = None;
                    receiver = Receiver::new(saved.profile.dialect());
                    update_broker_state(state, "Listening", false, seq, None);
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    seq = active_link.session.sequence_numbers();
                    link = None;
                    receiver = Receiver::new(saved.profile.dialect());
                    update_broker_state(state, "Listening", false, seq, Some(err.to_string()));
                    continue;
                }
            }
            if active_link.flush_tx().is_err() || active_link.is_disconnected() {
                seq = active_link.session.sequence_numbers();
                link = None;
                receiver = Receiver::new(saved.profile.dialect());
                update_broker_state(state, "Listening", false, seq, None);
                continue;
            }
            seq = active_link.session.sequence_numbers();
            let active = active_link.is_active();
            update_broker_state(
                state,
                if active { "Active" } else { "Logon" },
                active,
                seq,
                None,
            );
            let _ = active_link.poll_once(Duration::from_millis(10));
        } else {
            match listener.accept() {
                Ok((stream, _)) => {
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
                            update_broker_state(state, "Logon", false, seq, None);
                            link = Some(new_link);
                        }
                        Err(err) => {
                            update_broker_state(
                                state,
                                "Listening",
                                false,
                                seq,
                                Some(err.to_string()),
                            );
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let _ = listen_poll.poll(&mut listen_events, Some(Duration::from_millis(15)));
                }
                Err(err) => {
                    update_broker_state(state, "Error", false, seq, Some(err.to_string()));
                    break;
                }
            }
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
    update_broker_state(state, "Disconnected", false, seq, None);
}

fn update_broker_state(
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

fn serve_connection(
    link: &mut FastLink,
    engine: &mut BrokerEngine,
    saved: &SavedProfile,
    readiness: Option<&BrokerReadiness>,
    paired_with_initiators: bool,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    let mut receiver = Receiver::new(saved.profile.dialect());
    let mut signaled_active = false;
    while !abort.load(Ordering::Relaxed) && !link.is_disconnected() {
        let closed = receiver.read_and_process(link, |msg_type, fields, link_ref| {
            engine.on_inbound(msg_type, fields, link_ref)
        })?;
        if closed {
            break;
        }
        if !signaled_active && link.is_active() {
            signaled_active = true;
            if let Some(r) = readiness {
                r.set_active(saved.id, true);
            }
        }
        if stop.load(Ordering::Relaxed) && paired_with_initiators {
            break;
        }
        engine.fire_due_replies(link)?;
        if link.should_flush_now() {
            link.flush_tx()?;
        }
        if stop.load(Ordering::Relaxed)
            && engine.timers.is_empty()
            && link.tx_offset >= link.tx_buf.len()
        {
            break;
        }
        let wait = engine
            .next_timer_wait()
            .unwrap_or(Duration::from_millis(5))
            .min(Duration::from_millis(5));
        link.poll_once(wait)?;
    }
    let _ = link.flush_tx();
    link.logout_and_wait(&mut receiver, abort);
    Ok(())
}

/// Serves a single run on an already-active persistent broker `FastLink` without logging out.
/// Returns `Ok(true)` if the peer closed the connection mid-run, `Ok(false)` on clean completion.
fn serve_connection_run(
    link: &mut FastLink,
    receiver: &mut Receiver,
    engine: &mut BrokerEngine,
    paired_with_initiators: bool,
    stop: &AtomicBool,
    abort: &AtomicBool,
    shutdown: &AtomicBool,
) -> Result<bool> {
    while !abort.load(Ordering::Relaxed)
        && !shutdown.load(Ordering::Relaxed)
        && !link.is_disconnected()
    {
        let closed = receiver.read_and_process(link, |msg_type, fields, link_ref| {
            engine.on_inbound(msg_type, fields, link_ref)
        })?;
        if closed {
            return Ok(true);
        }
        if stop.load(Ordering::Relaxed) && paired_with_initiators {
            break;
        }
        engine.fire_due_replies(link)?;
        if link.should_flush_now() {
            link.flush_tx()?;
        }
        if stop.load(Ordering::Relaxed)
            && engine.timers.is_empty()
            && link.tx_offset >= link.tx_buf.len()
        {
            break;
        }
        let wait = engine
            .next_timer_wait()
            .unwrap_or(Duration::from_millis(5))
            .min(Duration::from_millis(5));
        link.poll_once(wait)?;
    }
    let _ = link.flush_tx();
    Ok(link.is_disconnected())
}

impl BrokerEngine {
    fn new(
        saved: &SavedProfile,
        run_tag: &str,
        broker_cfg: FastBrokerConfig,
        live: Arc<LiveCounters>,
    ) -> Self {
        let tag_mix = run_tag
            .bytes()
            .fold(0u64, |acc, b| acc.wrapping_mul(0x0100_0193) ^ u64::from(b));
        let seed = now().0 ^ saved.id.cast_unsigned().wrapping_mul(0x9e37_79b9) ^ tag_mix;
        Self {
            output: BrokerOutput {
                exec_prefix: format!("EX{}-{run_tag}-", saved.id),
                live,
                exec_seq: 0,
                last_reply_at: None,
            },
            order_id_prefix: format!("BRK{}-{run_tag}-", saved.id),
            cfg: broker_cfg,
            rng: FastRng::new(seed),
            orders: HashMap::with_capacity(16_384),
            cl_to_uid: HashMap::with_capacity(16_384),
            timers: BinaryHeap::new(),
            stats: SessionStats::for_profile(saved),
            order_seq: 0,
            first_order_at: None,
        }
    }
    fn next_delay(&mut self) -> Duration {
        let us = self
            .rng
            .range_u64(self.cfg.venue_delay_min_us, self.cfg.venue_delay_max_us);
        Duration::from_micros(us)
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        let Reverse((due, _)) = self.timers.peek()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    fn on_inbound(
        &mut self,
        msg_type: &[u8],
        fields: fix_codec::Fields<'_>,
        link: &mut FastLink,
    ) -> Result<()> {
        if msg_type == b"D"
            && let Some(dma) = &self.output.live.dma
        {
            let received = Instant::now();
            let cl_ord_id = tag_str(fields, 11).unwrap_or_default();
            let sec_cl_id = tag_str(fields, 526).unwrap_or_default();
            let link_id = tag_str(fields, 583).unwrap_or_default();
            let symbol = tag_str(fields, 55).unwrap_or_default();
            let side = tag_str(fields, 54).unwrap_or_default();
            let qty: u64 = tag_str(fields, 38)
                .and_then(|s| s.split('.').next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let price = tag_str(fields, 44);
            let sig = OrderSignature::new(symbol, side, qty, price);
            let matched = dma
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .order_received_with_meta(cl_ord_id, received, &[sec_cl_id, link_id], Some(&sig));
            if matched {
                self.output
                    .live
                    .dma_forward_matched
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        self.output
            .live
            .last_activity_ms
            .store(now().0, Ordering::Relaxed);
        match msg_type {
            b"D" => {
                self.first_order_at.get_or_insert_with(Instant::now);
                self.handle_new(fields, link)
            }
            b"G" => {
                self.first_order_at.get_or_insert_with(Instant::now);
                self.handle_replace(fields, link)
            }
            b"F" => {
                self.first_order_at.get_or_insert_with(Instant::now);
                self.handle_cancel(fields, link)
            }
            _ => Ok(()),
        }
    }

    fn handle_new(&mut self, fields: fix_codec::Fields<'_>, link: &mut FastLink) -> Result<()> {
        let cl_ord_id = tag_str(fields, 11).unwrap_or_default().to_owned();
        if cl_ord_id.is_empty() {
            return Ok(());
        }
        let symbol = tag_str(fields, 55).unwrap_or("SYM").to_owned();
        let side = tag_str(fields, 54).unwrap_or("1").to_owned();
        let qty: u64 = tag_str(fields, 38)
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(100)
            .max(1);
        let price = tag_str(fields, 44).unwrap_or("100.00").to_owned();

        self.order_seq += 1;
        let uid = self.order_seq;
        let mut digits = itoa::Buffer::new();
        let seq = digits.format(uid);
        let mut order_id = String::with_capacity(self.order_id_prefix.len() + seq.len());
        order_id.push_str(&self.order_id_prefix);
        order_id.push_str(seq);
        self.stats.orders_received += 1;
        self.output
            .live
            .broker_received
            .fetch_add(1, Ordering::Relaxed);

        let order = BrokerOrder {
            order_id,
            cl_ord_id: cl_ord_id.clone(),
            symbol,
            side,
            qty,
            cum_qty: 0,
            price,
        };
        self.orders.insert(uid, order);
        self.cl_to_uid.insert(cl_ord_id, uid);

        let delay = self.next_delay();
        if self.rng.pct_hit(self.cfg.reject_pct) {
            return self.dispatch_or_schedule(link, PlannedReply::Reject { uid }, delay);
        }
        if self.cfg.auto_ack {
            self.dispatch_or_schedule(link, PlannedReply::Ack { uid }, delay)?;
        }
        self.plan_fills(link, uid, qty, delay)
    }

    fn evict_order(&mut self, uid: u64) {
        if let Some(order) = self.orders.remove(&uid) {
            self.cl_to_uid.remove(&order.cl_ord_id);
        }
    }

    fn plan_fills(
        &mut self,
        link: &mut FastLink,
        uid: u64,
        total_qty: u64,
        mut cumulative_delay: Duration,
    ) -> Result<()> {
        let mut remaining = total_qty;
        let partials = u64::from(self.cfg.partial_fills);

        if partials > 0 && remaining > 1 {
            for idx in 0..partials {
                if remaining <= 1 {
                    break;
                }
                let slice = match self.cfg.partial_split {
                    PartialSplit::Equal => {
                        let denom = partials - idx + u64::from(self.cfg.full_fill_remainder);
                        (remaining / denom.max(1)).max(1).min(remaining - 1)
                    }
                    PartialSplit::FixedChunk { qty } => qty.max(1).min(remaining - 1),
                    PartialSplit::Percent { pct } => {
                        let raw_part =
                            u128::from(total_qty) * u128::from(pct.clamp(1, 99)) / 100u128;
                        u64::try_from(raw_part)
                            .unwrap_or(total_qty)
                            .max(1)
                            .min(remaining - 1)
                    }
                };
                remaining -= slice;
                cumulative_delay += self.next_delay();
                let reply = PlannedReply::Fill {
                    uid,
                    fill_qty: slice,
                    is_final: false,
                };
                self.dispatch_or_schedule(link, reply, cumulative_delay)?;
            }
        }

        if self.cfg.full_fill_remainder && remaining > 0 {
            cumulative_delay += self.next_delay();
            let reply = PlannedReply::Fill {
                uid,
                fill_qty: remaining,
                is_final: true,
            };
            self.dispatch_or_schedule(link, reply, cumulative_delay)?;
        }
        Ok(())
    }

    fn handle_replace(&mut self, fields: fix_codec::Fields<'_>, link: &mut FastLink) -> Result<()> {
        let cl_id = tag_str(fields, 11).unwrap_or_default().to_owned();
        let orig_id = tag_str(fields, 41).unwrap_or_default().to_owned();
        self.stats.replaces += 1;

        let Some(&uid) = self.cl_to_uid.get(&orig_id) else {
            self.send_cancel_reject(link, &cl_id, &orig_id, "2", "Replace rejected")?;
            return Ok(());
        };
        let Some(order) = self.orders.get_mut(&uid) else {
            return self.send_cancel_reject(link, &cl_id, &orig_id, "2", "Replace rejected");
        };
        if cl_id.is_empty() || self.cfg.replace_policy == BrokerReplacePolicy::Reject {
            return self.send_cancel_reject(link, &cl_id, &orig_id, "2", "Replace rejected");
        }
        if let Some(new_qty) = tag_str(fields, 38)
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse::<u64>().ok())
        {
            order.qty = new_qty.max(order.cum_qty);
        }
        if let Some(new_px) = tag_str(fields, 44) {
            new_px.clone_into(&mut order.price);
        }
        cl_id.clone_into(&mut order.cl_ord_id);
        let leaves = order.qty.saturating_sub(order.cum_qty);
        let ord_status = if leaves == 0 { "2" } else { "5" };
        self.output.send_exec_report(
            link,
            order,
            Some(&orig_id),
            "5",
            ord_status,
            0,
            leaves,
            None,
        )?;
        self.cl_to_uid.remove(&orig_id);
        if leaves == 0 {
            self.orders.remove(&uid);
        } else {
            self.cl_to_uid.insert(cl_id, uid);
        }
        Ok(())
    }

    fn handle_cancel(&mut self, fields: fix_codec::Fields<'_>, link: &mut FastLink) -> Result<()> {
        let cl_id = tag_str(fields, 11).unwrap_or_default().to_owned();
        let orig_id = tag_str(fields, 41).unwrap_or_default().to_owned();
        self.stats.cancels += 1;

        let Some(&uid) = self.cl_to_uid.get(&orig_id) else {
            self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel")?;
            return Ok(());
        };
        let Some(order) = self.orders.get_mut(&uid) else {
            self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel")?;
            return Ok(());
        };
        if cl_id.is_empty() {
            self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel")?;
            return Ok(());
        }
        match self.cfg.cancel_policy {
            BrokerCancelPolicy::Reject => {
                self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Cancel rejected")?;
            }
            BrokerCancelPolicy::FillBeforeCancel => {
                let rem = order.qty.saturating_sub(order.cum_qty);
                order.cum_qty = order.qty;
                let exec_type = if link.version == Version::Fix42 {
                    "2"
                } else {
                    "F"
                };
                self.output
                    .send_exec_report(link, order, None, exec_type, "2", rem, 0, None)?;
                self.evict_order(uid);
                self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel")?;
            }
            BrokerCancelPolicy::Ack => {
                order.cl_ord_id = cl_id;
                self.output
                    .send_exec_report(link, order, Some(&orig_id), "4", "4", 0, 0, None)?;
                self.cl_to_uid.remove(&orig_id);
                self.orders.remove(&uid);
            }
        }
        Ok(())
    }

    fn dispatch_or_schedule(
        &mut self,
        link: &mut FastLink,
        reply: PlannedReply,
        delay: Duration,
    ) -> Result<()> {
        if delay.is_zero() {
            self.emit_reply(link, reply)?;
        } else {
            self.timers.push(Reverse((Instant::now() + delay, reply)));
        }
        Ok(())
    }

    fn fire_due_replies(&mut self, link: &mut FastLink) -> Result<()> {
        let now_inst = Instant::now();
        while let Some(Reverse((due, _))) = self.timers.peek() {
            if *due > now_inst {
                break;
            }
            if let Some(Reverse((_, reply))) = self.timers.pop() {
                self.emit_reply(link, reply)?;
            }
        }
        Ok(())
    }

    fn emit_reply(&mut self, link: &mut FastLink, reply: PlannedReply) -> Result<()> {
        match reply {
            PlannedReply::Ack { uid } => {
                let Some(order) = self.orders.get(&uid) else {
                    return Ok(());
                };
                let leaves = order.qty.saturating_sub(order.cum_qty);
                self.stats.acks += 1;
                self.output
                    .send_exec_report(link, order, None, "0", "0", 0, leaves, None)
            }
            PlannedReply::Reject { uid } => {
                let Some(order) = self.orders.get_mut(&uid) else {
                    return Ok(());
                };
                self.stats.rejects += 1;
                self.output.send_exec_report(
                    link,
                    order,
                    None,
                    "8",
                    "8",
                    0,
                    0,
                    Some(&self.cfg.reject_text),
                )?;
                self.evict_order(uid);
                Ok(())
            }
            PlannedReply::Fill {
                uid,
                fill_qty,
                is_final,
            } => {
                let Some(order) = self.orders.get_mut(&uid) else {
                    return Ok(());
                };
                let rem = order.qty.saturating_sub(order.cum_qty);
                if rem == 0 {
                    self.evict_order(uid);
                    return Ok(());
                }
                let actual = if is_final { rem } else { fill_qty.min(rem) };
                order.cum_qty += actual;
                let leaves = order.qty.saturating_sub(order.cum_qty);
                let done = leaves == 0;
                if done {
                    self.stats.full_fills += 1;
                } else {
                    self.stats.partial_fills += 1;
                }
                let ord_status = if done { "2" } else { "1" };
                let exec_type = if link.version == Version::Fix42 {
                    ord_status
                } else {
                    "F"
                };
                self.output.send_exec_report(
                    link, order, None, exec_type, ord_status, actual, leaves, None,
                )?;
                if done {
                    self.evict_order(uid);
                }
                Ok(())
            }
        }
    }

    fn send_cancel_reject(
        &mut self,
        link: &mut FastLink,
        cl_ord_id: &str,
        orig_cl_ord_id: &str,
        response_to: &str,
        reason: &str,
    ) -> Result<()> {
        let res = link.queue_app_frame(b"9", |body, _| {
            body.field(37, b"NONE");
            if !cl_ord_id.is_empty() {
                body.field(11, cl_ord_id.as_bytes());
            }
            if !orig_cl_ord_id.is_empty() {
                body.field(41, orig_cl_ord_id.as_bytes());
            }
            body.field(39, b"8");
            body.field(434, response_to.as_bytes());
            body.field(102, b"0");
            body.field(58, reason.as_bytes());
        });
        self.stats.rejects += 1;
        self.output.last_reply_at = Some(Instant::now());
        self.output.live.broker_sent.fetch_add(1, Ordering::Relaxed);
        res
    }
}

impl BrokerOutput {
    #[allow(clippy::too_many_arguments)]
    fn send_exec_report(
        &mut self,
        link: &mut FastLink,
        order: &BrokerOrder,
        orig_cl_ord_id: Option<&str>,
        exec_type: &str,
        ord_status: &str,
        last_qty: u64,
        leaves_qty: u64,
        text: Option<&str>,
    ) -> Result<()> {
        self.exec_seq += 1;
        let version = link.version;
        let mut ex_buf = itoa::Buffer::new();
        let seq = ex_buf.format(self.exec_seq).as_bytes();
        let prefix = self.exec_prefix.as_bytes();
        let mut stack_buf = [0u8; 96];
        let mut heap_buf = Vec::new();
        let exec_id: &[u8] = if prefix.len() + seq.len() <= stack_buf.len() {
            stack_buf[..prefix.len()].copy_from_slice(prefix);
            stack_buf[prefix.len()..prefix.len() + seq.len()].copy_from_slice(seq);
            &stack_buf[..prefix.len() + seq.len()]
        } else {
            heap_buf.reserve(prefix.len() + seq.len());
            heap_buf.extend_from_slice(prefix);
            heap_buf.extend_from_slice(seq);
            &heap_buf
        };
        if let Some(dma) = &self.live.dma
            && let Some(kind) = ReplyKind::from_report(exec_type.as_bytes(), ord_status.as_bytes())
        {
            let submitted = Instant::now();
            dma.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .response_sent_with_qty(
                    &order.cl_ord_id,
                    std::str::from_utf8(exec_id).unwrap_or_default(),
                    kind,
                    last_qty,
                    submitted,
                );
        }
        link.queue_app_frame(b"8", |body, _| {
            body.field(37, order.order_id.as_bytes());
            body.field(11, order.cl_ord_id.as_bytes());
            if let Some(orig) = orig_cl_ord_id {
                body.field(41, orig.as_bytes());
            }
            body.field(17, exec_id);
            if version == Version::Fix42 {
                body.field(20, b"0");
            }
            body.field(150, exec_type.as_bytes());
            body.field(39, ord_status.as_bytes());
            body.field(55, order.symbol.as_bytes());
            body.field(54, order.side.as_bytes());
            body.field_u64(38, order.qty);
            body.field_u64(151, leaves_qty);
            body.field_u64(14, order.cum_qty);
            body.field(
                6,
                if order.cum_qty > 0 {
                    order.price.as_bytes()
                } else {
                    b"0"
                },
            );
            if last_qty > 0 {
                body.field_u64(32, last_qty);
                body.field(31, order.price.as_bytes());
            }
            if let Some(msg) = text
                && !msg.is_empty()
            {
                body.field(58, msg.as_bytes());
            }
        })?;
        self.last_reply_at = Some(Instant::now());
        self.live.broker_sent.fetch_add(1, Ordering::Relaxed);
        self.live.last_activity_ms.store(now().0, Ordering::Relaxed);
        Ok(())
    }
}
