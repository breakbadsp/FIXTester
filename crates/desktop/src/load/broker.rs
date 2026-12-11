//! High-speed non-blocking FIX Fast-Broker (Acceptor) simulator for OMS load testing.
//!
//! Supports 100k+ concurrent in-memory orders, immediate or delayed (timer-wheel)
//! Ack → N Partial Fills → Full Fill pipelines, Replace/Cancel policies, and Reject injection
//! with zero per-message SQLite overhead.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io::ErrorKind;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use fix_dict::Version;
use fix_session::SequenceNumbers;
use mio::net::TcpListener;
use mio::{Events, Interest, Poll, Token};

use crate::Result;
use crate::model::now;
use crate::store::SavedProfile;

use super::config::{
    BatchingConfig, BrokerCancelPolicy, BrokerReplacePolicy, FastBrokerConfig, PartialSplit,
};
use super::initiator::LiveCounters;
use super::metrics::SessionStats;
use super::wire::{FastLink, FastRng, extract_tag_str, push_tag_str, push_tag_u64};

const LISTEN_TOKEN: Token = Token(0);

#[derive(Debug)]
pub struct BrokerOutcome {
    pub stats: SessionStats,
    pub final_seq: SequenceNumbers,
}

#[derive(Debug, Clone)]
struct BrokerOrder {
    order_id: String,
    cl_ord_id: String,
    symbol: String,
    side: String,
    qty: u64,
    cum_qty: u64,
    price: String,
    closed: bool,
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

struct BrokerEngine {
    version: Version,
    cfg: FastBrokerConfig,
    rng: FastRng,
    live: Arc<LiveCounters>,
    orders: HashMap<u64, BrokerOrder>,
    cl_to_uid: HashMap<String, u64>,
    timers: BinaryHeap<Reverse<(Instant, PlannedReply)>>,
    stats: SessionStats,
    order_seq: u64,
    exec_seq: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn run_broker_worker(
    saved: &SavedProfile,
    mut seq: SequenceNumbers,
    broker_cfg: FastBrokerConfig,
    batching: &BatchingConfig,
    live: Arc<LiveCounters>,
    ready: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> BrokerOutcome {
    let profile_id = saved.id;
    let profile_name = saved.profile.name.clone();
    match run_broker_inner(
        saved, &mut seq, broker_cfg, batching, live, ready, stop, abort,
    ) {
        Ok(outcome) => outcome,
        Err(err) => BrokerOutcome {
            stats: SessionStats {
                profile_id,
                name: profile_name,
                role: "acceptor".into(),
                error: Some(err.to_string()),
                ..SessionStats::default()
            },
            final_seq: seq,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn run_broker_inner(
    saved: &SavedProfile,
    seq: &mut SequenceNumbers,
    broker_cfg: FastBrokerConfig,
    batching: &BatchingConfig,
    live: Arc<LiveCounters>,
    ready: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    abort: &Arc<AtomicBool>,
) -> Result<BrokerOutcome> {
    let mut listener = TcpListener::bind(saved.profile.address)?;
    let mut listen_poll = Poll::new()?;
    let mut listen_events = Events::with_capacity(8);
    listen_poll
        .registry()
        .register(&mut listener, LISTEN_TOKEN, Interest::READABLE)?;
    ready.store(true, Ordering::Release);

    let seed = now().0 ^ saved.id.cast_unsigned().wrapping_mul(0x9e37_79b9);
    let mut engine = BrokerEngine {
        version: saved.profile.version,
        cfg: broker_cfg,
        rng: FastRng::new(seed),
        live,
        orders: HashMap::with_capacity(16_384),
        cl_to_uid: HashMap::with_capacity(16_384),
        timers: BinaryHeap::new(),
        stats: SessionStats {
            profile_id: saved.id,
            name: saved.profile.name.clone(),
            role: "acceptor".into(),
            ..SessionStats::default()
        },
        order_seq: 0,
        exec_seq: 0,
    };

    while !stop.load(Ordering::Relaxed) && !abort.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let mut link = FastLink::new(stream, &saved.profile, *seq, batching.clone())?;
                let conn_res = serve_connection(&mut link, &mut engine, stop, abort);
                link.send_logout_and_flush();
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
                conn_res?;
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
    })
}

fn serve_connection(
    link: &mut FastLink,
    engine: &mut BrokerEngine,
    stop: &AtomicBool,
    abort: &AtomicBool,
) -> Result<()> {
    while !abort.load(Ordering::Relaxed) && !link.is_disconnected() {
        let closed = link.read_and_process(|msg_type, raw, link_ref| {
            engine.on_inbound(msg_type, raw, link_ref);
        })?;
        if closed {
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
    Ok(())
}

impl BrokerEngine {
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

    fn on_inbound(&mut self, msg_type: &[u8], raw: &[u8], link: &mut FastLink) {
        match msg_type {
            b"D" => self.handle_new(raw, link),
            b"G" => self.handle_replace(raw, link),
            b"F" => self.handle_cancel(raw, link),
            _ => {}
        }
    }

    fn handle_new(&mut self, raw: &[u8], link: &mut FastLink) {
        let cl_ord_id = extract_tag_str(raw, 11).unwrap_or_default().to_owned();
        if cl_ord_id.is_empty() {
            return;
        }
        let symbol = extract_tag_str(raw, 55).unwrap_or("SYM").to_owned();
        let side = extract_tag_str(raw, 54).unwrap_or("1").to_owned();
        let qty: u64 = extract_tag_str(raw, 38)
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(100)
            .max(1);
        let price = extract_tag_str(raw, 44).unwrap_or("100.00").to_owned();

        self.order_seq += 1;
        let uid = self.order_seq;
        let order_id = format!("BRK-{uid}");
        self.stats.orders_received += 1;
        self.live.broker_received.fetch_add(1, Ordering::Relaxed);

        let order = BrokerOrder {
            order_id,
            cl_ord_id: cl_ord_id.clone(),
            symbol,
            side,
            qty,
            cum_qty: 0,
            price,
            closed: false,
        };
        self.orders.insert(uid, order);
        self.cl_to_uid.insert(cl_ord_id, uid);

        if self.rng.pct_hit(self.cfg.reject_pct) {
            self.dispatch_or_schedule(link, PlannedReply::Reject { uid });
            return;
        }
        if self.cfg.auto_ack {
            self.dispatch_or_schedule(link, PlannedReply::Ack { uid });
        }
        self.plan_fills(link, uid, qty);
    }

    fn evict_order(&mut self, uid: u64) {
        if let Some(order) = self.orders.remove(&uid) {
            self.cl_to_uid.remove(&order.cl_ord_id);
        }
    }

    fn plan_fills(&mut self, link: &mut FastLink, uid: u64, total_qty: u64) {
        let mut remaining = total_qty;
        let partials = u64::from(self.cfg.partial_fills);
        let base_delay = self.next_delay();
        let mut cumulative_delay = base_delay;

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
                if cumulative_delay.is_zero() {
                    let _ = self.emit_reply(link, reply);
                } else {
                    self.timers
                        .push(Reverse((Instant::now() + cumulative_delay, reply)));
                }
            }
        }

        if self.cfg.full_fill_remainder && remaining > 0 {
            cumulative_delay += self.next_delay();
            let reply = PlannedReply::Fill {
                uid,
                fill_qty: remaining,
                is_final: true,
            };
            if cumulative_delay.is_zero() {
                let _ = self.emit_reply(link, reply);
            } else {
                self.timers
                    .push(Reverse((Instant::now() + cumulative_delay, reply)));
            }
        }
    }

    fn handle_replace(&mut self, raw: &[u8], link: &mut FastLink) {
        let cl_id = extract_tag_str(raw, 11).unwrap_or_default().to_owned();
        let orig_id = extract_tag_str(raw, 41).unwrap_or_default().to_owned();
        self.stats.replaces += 1;

        let Some(&uid) = self.cl_to_uid.get(&orig_id) else {
            let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "2", "Replace rejected");
            return;
        };
        if self.cfg.replace_policy == BrokerReplacePolicy::Reject
            || self.orders.get(&uid).is_none_or(|o| o.closed)
        {
            let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "2", "Replace rejected");
            return;
        }
        let mut done_now = false;
        let snapshot = if let Some(order) = self.orders.get_mut(&uid) {
            if let Some(new_qty) = extract_tag_str(raw, 38)
                .and_then(|s| s.split('.').next())
                .and_then(|s| s.parse::<u64>().ok())
            {
                order.qty = new_qty.max(order.cum_qty);
            }
            if let Some(new_px) = extract_tag_str(raw, 44) {
                new_px.clone_into(&mut order.price);
            }
            cl_id.clone_into(&mut order.cl_ord_id);
            let leaves = order.qty.saturating_sub(order.cum_qty);
            if leaves == 0 {
                order.closed = true;
                done_now = true;
            }
            Some((order.clone(), leaves))
        } else {
            None
        };
        self.cl_to_uid.remove(&orig_id);
        if let Some((order, leaves)) = snapshot {
            if done_now {
                self.orders.remove(&uid);
            } else {
                self.cl_to_uid.insert(cl_id, uid);
            }
            let ord_status = if leaves == 0 { "2" } else { "5" };
            let _ = self.send_exec_report(
                link,
                &order,
                Some(&orig_id),
                "5",
                ord_status,
                0,
                leaves,
                None,
            );
        }
    }

    fn handle_cancel(&mut self, raw: &[u8], link: &mut FastLink) {
        let cl_id = extract_tag_str(raw, 11).unwrap_or_default().to_owned();
        let orig_id = extract_tag_str(raw, 41).unwrap_or_default().to_owned();
        self.stats.cancels += 1;

        let Some(&uid) = self.cl_to_uid.get(&orig_id) else {
            let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel");
            return;
        };
        let Some(order) = self.orders.get_mut(&uid) else {
            let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel");
            return;
        };
        if order.closed {
            let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel");
            return;
        }
        match self.cfg.cancel_policy {
            BrokerCancelPolicy::Reject => {
                let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Cancel rejected");
            }
            BrokerCancelPolicy::FillBeforeCancel => {
                let rem = order.qty.saturating_sub(order.cum_qty);
                order.cum_qty = order.qty;
                order.closed = true;
                let snapshot = order.clone();
                self.evict_order(uid);
                let exec_type = if self.version == Version::Fix42 {
                    "2"
                } else {
                    "F"
                };
                let _ = self.send_exec_report(link, &snapshot, None, exec_type, "2", rem, 0, None);
                let _ = self.send_cancel_reject(link, &cl_id, &orig_id, "1", "Too late to cancel");
            }
            BrokerCancelPolicy::Ack => {
                order.closed = true;
                let mut snapshot = order.clone();
                cl_id.clone_into(&mut snapshot.cl_ord_id);
                self.evict_order(uid);
                let _ =
                    self.send_exec_report(link, &snapshot, Some(&orig_id), "4", "4", 0, 0, None);
            }
        }
    }

    fn dispatch_or_schedule(&mut self, link: &mut FastLink, reply: PlannedReply) {
        let delay = self.next_delay();
        if delay.is_zero() {
            let _ = self.emit_reply(link, reply);
        } else {
            self.timers.push(Reverse((Instant::now() + delay, reply)));
        }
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

    #[allow(clippy::too_many_lines)]
    fn emit_reply(&mut self, link: &mut FastLink, reply: PlannedReply) -> Result<()> {
        match reply {
            PlannedReply::Ack { uid } => {
                let Some(order) = self.orders.get(&uid).cloned() else {
                    return Ok(());
                };
                if order.closed {
                    return Ok(());
                }
                let leaves = order.qty.saturating_sub(order.cum_qty);
                self.stats.acks += 1;
                self.send_exec_report(link, &order, None, "0", "0", 0, leaves, None)
            }
            PlannedReply::Reject { uid } => {
                let Some(order) = self.orders.get_mut(&uid) else {
                    return Ok(());
                };
                order.closed = true;
                let snap = order.clone();
                self.evict_order(uid);
                let text = self.cfg.reject_text.clone();
                self.stats.rejects += 1;
                self.send_exec_report(link, &snap, None, "8", "8", 0, 0, Some(&text))
            }
            PlannedReply::Fill {
                uid,
                fill_qty,
                is_final,
            } => {
                let Some(order) = self.orders.get_mut(&uid) else {
                    return Ok(());
                };
                if order.closed {
                    return Ok(());
                }
                let rem = order.qty.saturating_sub(order.cum_qty);
                if rem == 0 {
                    order.closed = true;
                    self.evict_order(uid);
                    return Ok(());
                }
                let actual = if is_final { rem } else { fill_qty.min(rem) };
                order.cum_qty += actual;
                let leaves = order.qty.saturating_sub(order.cum_qty);
                let done = leaves == 0;
                if done {
                    order.closed = true;
                    self.stats.full_fills += 1;
                } else {
                    self.stats.partial_fills += 1;
                }
                let snap = order.clone();
                if done {
                    self.evict_order(uid);
                }
                let (exec_type, ord_status) = if done {
                    (
                        if self.version == Version::Fix42 {
                            "2"
                        } else {
                            "F"
                        },
                        "2",
                    )
                } else {
                    (
                        if self.version == Version::Fix42 {
                            "1"
                        } else {
                            "F"
                        },
                        "1",
                    )
                };
                self.send_exec_report(
                    link, &snap, None, exec_type, ord_status, actual, leaves, None,
                )
            }
        }
    }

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
        let mut body = std::mem::take(&mut link.body_scratch);
        body.clear();
        push_tag_str(&mut body, 37, &order.order_id);
        push_tag_str(&mut body, 11, &order.cl_ord_id);
        if let Some(orig) = orig_cl_ord_id {
            push_tag_str(&mut body, 41, orig);
        }
        let mut ex_buf = itoa::Buffer::new();
        body.extend_from_slice(b"17=EX-");
        body.extend_from_slice(ex_buf.format(self.exec_seq).as_bytes());
        body.push(1);
        if self.version == Version::Fix42 {
            push_tag_str(&mut body, 20, "0");
        }
        push_tag_str(&mut body, 150, exec_type);
        push_tag_str(&mut body, 39, ord_status);
        push_tag_str(&mut body, 55, &order.symbol);
        push_tag_str(&mut body, 54, &order.side);
        push_tag_u64(&mut body, 38, order.qty);
        push_tag_u64(&mut body, 151, leaves_qty);
        push_tag_u64(&mut body, 14, order.cum_qty);
        push_tag_str(
            &mut body,
            6,
            if order.cum_qty > 0 { &order.price } else { "0" },
        );
        if last_qty > 0 {
            push_tag_u64(&mut body, 32, last_qty);
            push_tag_str(&mut body, 31, &order.price);
        }
        if let Some(msg) = text
            && !msg.is_empty()
        {
            push_tag_str(&mut body, 58, msg);
        }
        let res = link.queue_app_frame(b"8", &body);
        link.body_scratch = body;
        self.live.broker_sent.fetch_add(1, Ordering::Relaxed);
        res
    }

    fn send_cancel_reject(
        &mut self,
        link: &mut FastLink,
        cl_ord_id: &str,
        orig_cl_ord_id: &str,
        response_to: &str,
        reason: &str,
    ) -> Result<()> {
        let mut body = std::mem::take(&mut link.body_scratch);
        body.clear();
        push_tag_str(&mut body, 37, "NONE");
        push_tag_str(&mut body, 11, cl_ord_id);
        push_tag_str(&mut body, 41, orig_cl_ord_id);
        push_tag_str(&mut body, 39, "8");
        push_tag_str(&mut body, 434, response_to);
        push_tag_str(&mut body, 102, "0");
        push_tag_str(&mut body, 58, reason);
        let res = link.queue_app_frame(b"9", &body);
        link.body_scratch = body;
        self.stats.rejects += 1;
        self.live.broker_sent.fetch_add(1, Ordering::Relaxed);
        res
    }
}
