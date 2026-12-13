use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use super::metrics::{Quantiles, extract_quantiles, new_hist, record_us};

pub(super) const DMA_CAPACITY: usize = 65_536;
const ID_BYTES_MAX: usize = 128;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DmaDiagnostics {
    pub unmatched_order_sends: u64,
    pub unmatched_order_receives: u64,
    pub unmatched_response_sends: u64,
    pub unmatched_response_receives: u64,
    pub duplicate_events: u64,
    pub capacity_exceeded: u64,
    pub invalid_ids: u64,
    pub invalid_timestamps: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DmaReport {
    pub order_forward: Quantiles,
    pub ack_return: Quantiles,
    pub fill_return: Quantiles,
    pub diagnostics: DmaDiagnostics,
}

impl DmaDiagnostics {
    pub fn has_errors(&self) -> bool {
        [
            self.unmatched_order_sends,
            self.unmatched_order_receives,
            self.unmatched_response_sends,
            self.unmatched_response_receives,
            self.duplicate_events,
            self.capacity_exceeded,
            self.invalid_ids,
            self.invalid_timestamps,
        ]
        .iter()
        .any(|count| *count != 0)
    }

    pub fn summary(&self) -> String {
        format!(
            "Unmatched order send/receive: {}/{}; unmatched response send/receive: {}/{}; duplicate events: {}; capacity exceeded: {}; invalid IDs: {}; invalid timestamps: {}.",
            self.unmatched_order_sends,
            self.unmatched_order_receives,
            self.unmatched_response_sends,
            self.unmatched_response_receives,
            self.duplicate_events,
            self.capacity_exceeded,
            self.invalid_ids,
            self.invalid_timestamps,
        )
    }
}

impl DmaReport {
    pub fn latencies(&self) -> [(&'static str, &Quantiles); 3] {
        [
            ("DMA order forward", &self.order_forward),
            ("DMA Ack return", &self.ack_return),
            ("DMA fill return", &self.fill_return),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplyKind {
    Ack,
    Fill,
}

impl ReplyKind {
    pub fn from_exec_type(value: &[u8]) -> Option<Self> {
        match value {
            b"0" => Some(Self::Ack),
            b"1" | b"2" | b"F" => Some(Self::Fill),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct ReplyTiming {
    sent: Instant,
    kind: ReplyKind,
    received: bool,
}

#[derive(Debug)]
struct OrderTiming {
    sent: Instant,
    warmup: bool,
    received: bool,
    terminal: bool,
    pending_responses: usize,
    replies: HashMap<String, ReplyTiming>,
}

#[derive(Debug)]
pub(super) struct DmaTracker {
    capacity: usize,
    orders: HashMap<String, OrderTiming>,
    completed: HashSet<String>,
    completed_order: VecDeque<String>,
    response_count: usize,
    forward: Histogram<u64>,
    ack: Histogram<u64>,
    fill: Histogram<u64>,
    diagnostics: DmaDiagnostics,
}

impl DmaTracker {
    pub fn new(capacity: usize) -> crate::Result<Self> {
        assert!(capacity > 0);
        Ok(Self {
            capacity,
            orders: HashMap::new(),
            completed: HashSet::new(),
            completed_order: VecDeque::new(),
            response_count: 0,
            forward: new_hist()?,
            ack: new_hist()?,
            fill: new_hist()?,
            diagnostics: DmaDiagnostics::default(),
        })
    }

    fn valid_id(&mut self, id: &str) -> bool {
        if id.is_empty() || id.len() > ID_BYTES_MAX {
            self.diagnostics.invalid_ids += 1;
            return false;
        }
        true
    }

    pub fn order_sent(&mut self, id: &str, at: Instant, warmup: bool) {
        if !self.valid_id(id) {
            return;
        }
        if self.orders.contains_key(id) || self.completed.contains(id) {
            self.diagnostics.duplicate_events += 1;
        } else if self.orders.len() == self.capacity {
            self.diagnostics.capacity_exceeded += 1;
        } else {
            self.orders.insert(
                id.into(),
                OrderTiming {
                    sent: at,
                    warmup,
                    received: false,
                    terminal: false,
                    pending_responses: 0,
                    replies: HashMap::new(),
                },
            );
        }
    }

    pub fn order_received(&mut self, id: &str, at: Instant) {
        if !self.valid_id(id) {
            return;
        }
        let Some(order) = self.orders.get_mut(id) else {
            if self.completed.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else {
                self.diagnostics.unmatched_order_receives += 1;
            }
            return;
        };
        if order.received {
            self.diagnostics.duplicate_events += 1;
            return;
        }
        order.received = true;
        if let Some(elapsed) = at.checked_duration_since(order.sent) {
            if !order.warmup {
                record(&mut self.forward, elapsed);
            }
        } else {
            self.diagnostics.invalid_timestamps += 1;
        }
    }

    pub fn response_sent(&mut self, id: &str, exec: &str, kind: ReplyKind, at: Instant) {
        if !self.valid_id(id) || !self.valid_id(exec) {
            return;
        }
        let Some(order) = self.orders.get_mut(id) else {
            if self.completed.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else {
                self.diagnostics.unmatched_response_sends += 1;
            }
            return;
        };
        if order.replies.contains_key(exec) {
            self.diagnostics.duplicate_events += 1;
        } else if self.response_count == self.capacity {
            self.diagnostics.capacity_exceeded += 1;
        } else {
            order.replies.insert(
                exec.into(),
                ReplyTiming {
                    sent: at,
                    kind,
                    received: false,
                },
            );
            order.pending_responses += 1;
            self.response_count += 1;
        }
    }

    pub fn response_received(
        &mut self,
        id: &str,
        exec: &str,
        kind: Option<ReplyKind>,
        at: Instant,
        terminal: bool,
    ) {
        if kind.is_none() && !terminal {
            return;
        }
        if !self.valid_id(id) {
            return;
        }
        if kind.is_some() && !self.valid_id(exec) {
            return;
        }
        let Some(order) = self.orders.get_mut(id) else {
            if self.completed.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else if kind.is_some() {
                self.diagnostics.unmatched_response_receives += 1;
            }
            return;
        };
        order.terminal |= terminal;
        if let Some(kind) = kind {
            match order.replies.get_mut(exec) {
                Some(reply) if reply.kind == kind && !reply.received => {
                    reply.received = true;
                    order.pending_responses -= 1;
                    if let Some(elapsed) = at.checked_duration_since(reply.sent) {
                        if !order.warmup {
                            record(
                                match kind {
                                    ReplyKind::Ack => &mut self.ack,
                                    ReplyKind::Fill => &mut self.fill,
                                },
                                elapsed,
                            );
                        }
                    } else {
                        self.diagnostics.invalid_timestamps += 1;
                    }
                }
                Some(reply) if reply.received => self.diagnostics.duplicate_events += 1,
                _ => self.diagnostics.unmatched_response_receives += 1,
            }
        }
        if order.terminal && order.received && order.pending_responses == 0 {
            self.retire(id);
        }
    }

    fn retire(&mut self, id: &str) {
        if let Some(order) = self.orders.remove(id) {
            self.response_count -= order.replies.len();
            if self.completed_order.len() == self.capacity
                && let Some(old) = self.completed_order.pop_front()
            {
                self.completed.remove(&old);
            }
            self.completed.insert(id.into());
            self.completed_order.push_back(id.into());
        }
    }

    pub(super) fn measurements(&self) -> super::measurements::DmaData {
        super::measurements::DmaData {
            order_forward: (&self.forward).into(),
            ack_return: (&self.ack).into(),
            fill_return: (&self.fill).into(),
        }
    }

    pub fn report(&self) -> DmaReport {
        let mut diagnostics = self.diagnostics.clone();
        diagnostics.unmatched_order_sends +=
            self.orders.values().filter(|order| !order.received).count() as u64;
        diagnostics.unmatched_response_sends += self
            .orders
            .values()
            .map(|order| order.pending_responses as u64)
            .sum::<u64>();
        DmaReport {
            order_forward: extract_quantiles(&self.forward),
            ack_return: extract_quantiles(&self.ack),
            fill_return: extract_quantiles(&self.fill),
            diagnostics,
        }
    }
}

fn record(histogram: &mut Histogram<u64>, elapsed: Duration) {
    record_us(
        histogram,
        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_measures_each_direction_and_excludes_broker_delay() {
        let mut tracker = DmaTracker::new(16).unwrap();
        let t = Instant::now();
        tracker.order_sent("N1", t, false);
        tracker.order_received("N1", t + Duration::from_micros(10));
        tracker.response_sent("N1", "ACK1", ReplyKind::Ack, t + Duration::from_millis(2));
        tracker.response_received(
            "N1",
            "ACK1",
            Some(ReplyKind::Ack),
            t + Duration::from_micros(2020),
            false,
        );
        tracker.response_sent("N1", "FILL1", ReplyKind::Fill, t + Duration::from_millis(3));
        tracker.response_received(
            "N1",
            "FILL1",
            Some(ReplyKind::Fill),
            t + Duration::from_micros(3030),
            false,
        );
        tracker.response_sent("N1", "FILL2", ReplyKind::Fill, t + Duration::from_millis(4));
        tracker.response_received(
            "N1",
            "FILL2",
            Some(ReplyKind::Fill),
            t + Duration::from_micros(4040),
            true,
        );
        let report = tracker.report();
        assert_eq!(report.order_forward.count, 1);
        assert_eq!(report.order_forward.p99_us, 10);
        assert_eq!(report.ack_return.count, 1);
        assert_eq!(report.ack_return.p99_us, 20);
        assert_eq!(report.fill_return.count, 2);
        assert_eq!(report.fill_return.min_us, 30);
        assert_eq!(report.fill_return.max_us, 40);
        assert_eq!(report.diagnostics.unmatched_order_sends, 0);
        assert_eq!(report.diagnostics.unmatched_response_sends, 0);
        assert!(!report.diagnostics.has_errors());
    }

    #[test]
    fn warmup_excludes_all_three_dma_histograms() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(4).unwrap();
        tracker.order_sent("N1", t, true);
        tracker.order_received("N1", t + Duration::from_micros(10));
        tracker.response_sent("N1", "F1", ReplyKind::Fill, t + Duration::from_micros(20));
        tracker.response_received(
            "N1",
            "F1",
            Some(ReplyKind::Fill),
            t + Duration::from_micros(30),
            true,
        );
        let report = tracker.report();
        assert!(report.latencies().iter().all(|(_, q)| q.count == 0));
        assert!(!report.diagnostics.has_errors());
    }

    #[test]
    fn rewritten_ids_never_create_latency_samples() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(4).unwrap();
        tracker.order_sent("CLIENT-ID", t, false);
        tracker.order_received("OMS-ID", t);
        tracker.response_sent("OMS-ID", "BROKER-EXEC", ReplyKind::Ack, t);
        tracker.response_received("CLIENT-ID", "OMS-EXEC", Some(ReplyKind::Ack), t, false);
        let report = tracker.report();
        assert!(report.latencies().iter().all(|(_, q)| q.count == 0));
        assert_eq!(report.diagnostics.unmatched_order_sends, 1);
        assert_eq!(report.diagnostics.unmatched_order_receives, 1);
        assert_eq!(report.diagnostics.unmatched_response_sends, 1);
        assert_eq!(report.diagnostics.unmatched_response_receives, 1);
    }

    #[test]
    fn duplicates_do_not_change_sample_counts() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(4).unwrap();
        tracker.order_sent("N1", t, false);
        tracker.order_sent("N1", t, false);
        tracker.order_received("N1", t);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A1", ReplyKind::Ack, t);
        tracker.response_sent("N1", "A1", ReplyKind::Ack, t);
        tracker.response_received("N1", "A1", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "A1", Some(ReplyKind::Ack), t, false);
        tracker.response_sent("N1", "F1", ReplyKind::Fill, t);
        tracker.response_received("N1", "F1", Some(ReplyKind::Fill), t, true);
        tracker.response_received("N1", "F1", Some(ReplyKind::Fill), t, true);
        let report = tracker.report();
        assert_eq!(report.order_forward.count, 1);
        assert_eq!(report.ack_return.count, 1);
        assert_eq!(report.fill_return.count, 1);
        assert_eq!(report.diagnostics.duplicate_events, 5);
    }

    #[test]
    fn all_reply_arrival_orders_preserve_exact_matching() {
        for permutation in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut tracker = DmaTracker::new(4).unwrap();
            let t = Instant::now();
            tracker.order_sent("N1", t, false);
            tracker.order_received("N1", t);
            let replies = [
                ("A", ReplyKind::Ack),
                ("P", ReplyKind::Fill),
                ("F", ReplyKind::Fill),
            ];
            for (id, kind) in replies {
                tracker.response_sent("N1", id, kind, t);
            }
            for (step, index) in permutation.into_iter().enumerate() {
                let (id, kind) = replies[index];
                tracker.response_received(
                    "N1",
                    id,
                    Some(kind),
                    t + Duration::from_micros((step as u64 + 1) * 10),
                    id == "F",
                );
            }
            let report = tracker.report();
            assert_eq!(report.ack_return.count, 1);
            assert_eq!(report.fill_return.count, 2);
            assert!(!report.diagnostics.has_errors(), "{permutation:?}");
        }
    }

    #[test]
    fn response_ids_are_scoped_to_the_order() {
        let mut tracker = DmaTracker::new(4).unwrap();
        let t = Instant::now();
        for (order, us) in [("N1", 10), ("N2", 20)] {
            tracker.order_sent(order, t, false);
            tracker.order_received(order, t);
            tracker.response_sent(order, "EX-1", ReplyKind::Fill, t);
            tracker.response_received(
                order,
                "EX-1",
                Some(ReplyKind::Fill),
                t + Duration::from_micros(us),
                true,
            );
        }
        let report = tracker.report();
        assert_eq!(report.fill_return.count, 2);
        assert_eq!(report.fill_return.min_us, 10);
        assert_eq!(report.fill_return.max_us, 20);
        assert!(!report.diagnostics.has_errors());
    }

    #[test]
    fn pending_events_are_not_evicted_at_capacity() {
        let mut tracker = DmaTracker::new(2).unwrap();
        let t = Instant::now();
        tracker.order_sent("N1", t, false);
        tracker.order_sent("N2", t, false);
        tracker.order_sent("N3", t, false);
        tracker.order_received("N3", t);
        let report = tracker.report();
        assert_eq!(report.diagnostics.capacity_exceeded, 1);
        assert_eq!(report.diagnostics.unmatched_order_sends, 2);
        assert_eq!(report.diagnostics.unmatched_order_receives, 1);
        tracker.order_received("N1", t + Duration::from_micros(10));
        assert_eq!(tracker.report().order_forward.p99_us, 10);
    }

    #[test]
    fn response_capacity_is_released_and_completed_history_is_bounded() {
        let mut tracker = DmaTracker::new(2).unwrap();
        let t = Instant::now();
        tracker.order_sent("N1", t, false);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A", ReplyKind::Ack, t);
        tracker.response_sent("N1", "F", ReplyKind::Fill, t);
        tracker.response_sent("N1", "OVERFLOW", ReplyKind::Fill, t);
        tracker.response_received("N1", "A", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "F", Some(ReplyKind::Fill), t, true);
        for index in 2..10 {
            let id = format!("N{index}");
            tracker.order_sent(&id, t, false);
            tracker.order_received(&id, t);
            tracker.response_sent(&id, "F", ReplyKind::Fill, t);
            tracker.response_received(&id, "F", Some(ReplyKind::Fill), t, true);
        }
        assert_eq!(tracker.report().fill_return.count, 9);
        assert_eq!(tracker.report().diagnostics.capacity_exceeded, 1);
        assert!(tracker.orders.is_empty());
        assert_eq!(tracker.response_count, 0);
        assert_eq!(tracker.completed.len(), 2);
        assert_eq!(tracker.completed_order.len(), 2);
        tracker.response_received("N1", "F", Some(ReplyKind::Fill), t, true);
        assert_eq!(tracker.report().fill_return.count, 9);
        assert_eq!(tracker.report().diagnostics.unmatched_response_receives, 1);
    }

    #[test]
    fn missing_ids_and_invalid_time_order_are_reported() {
        let mut tracker = DmaTracker::new(4).unwrap();
        let t = Instant::now();
        tracker.order_sent("", t, false);
        tracker.order_sent(&"X".repeat(ID_BYTES_MAX + 1), t, false);
        tracker.order_sent("N1", t + Duration::from_micros(10), false);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A", ReplyKind::Ack, t + Duration::from_micros(10));
        tracker.response_received("N1", "", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "A", Some(ReplyKind::Fill), t, false);
        tracker.response_received("N1", "A", Some(ReplyKind::Ack), t, false);
        let report = tracker.report();
        assert!(report.latencies().iter().all(|(_, q)| q.count == 0));
        assert_eq!(report.diagnostics.invalid_ids, 3);
        assert_eq!(report.diagnostics.invalid_timestamps, 2);
        assert_eq!(report.diagnostics.unmatched_response_receives, 1);
    }
}
