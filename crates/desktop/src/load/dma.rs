use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use super::dma_chart::{DmaChart, PathTiming};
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
#[serde(default)]
pub struct DmaReport {
    pub partial_fill_return: Quantiles,
    pub full_fill_return: Quantiles,
    pub combined_ack: Quantiles,
    pub broker_ack: Quantiles,
    pub broker_first_fill: Quantiles,
    pub broker_full_fill: Quantiles,
    pub pending_new: Option<Quantiles>,
    pub charts: Vec<DmaChart>,
    pub matched: u64,
    pub submitted: u64,
    pub open_acked: u64,
    pub awaiting_ack: u64,
    pub injection_secs: f64,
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
    pub fn paths(&self) -> Vec<(&'static str, &Quantiles)> {
        let mut rows = vec![
            ("DMA order forward", &self.order_forward),
            ("DMA Ack return", &self.ack_return),
            ("DMA fill return", &self.fill_return),
        ];
        if !self.charts.is_empty() {
            rows.extend([
                ("DMA partial fill return", &self.partial_fill_return),
                ("DMA full fill return", &self.full_fill_return),
                ("DMA forward + Ack return", &self.combined_ack),
            ]);
        }
        rows
    }

    pub fn broker(&self) -> [(&'static str, &Quantiles); 3] {
        [
            ("Broker receipt → Ack", &self.broker_ack),
            ("Broker receipt → first fill", &self.broker_first_fill),
            ("Broker receipt → full fill", &self.broker_full_fill),
        ]
    }

    pub fn latencies(&self) -> Vec<(&'static str, &Quantiles)> {
        let mut rows = self.paths();
        if !self.charts.is_empty() {
            rows.extend(self.broker());
        }
        if let Some(q) = &self.pending_new {
            rows.push(("New → OMS Pending New", q));
        }
        rows
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn coverage(&self) -> String {
        if self.submitted == 0 {
            return "No correlation totals".into();
        }
        format!(
            "Matched {}/{} sends ({:.2}%, including warmup) · Open with Ack {} · Awaiting Ack {}",
            self.matched,
            self.submitted,
            100.0 * self.matched as f64 / self.submitted as f64,
            self.open_acked,
            self.awaiting_ack
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplyKind {
    Ack,
    PartialFill,
    FullFill,
}

impl ReplyKind {
    pub fn from_report(value: &[u8], status: &[u8]) -> Option<Self> {
        match value {
            b"0" => Some(Self::Ack),
            b"2" => Some(Self::FullFill),
            b"F" if status == b"2" => Some(Self::FullFill),
            b"1" | b"F" => Some(Self::PartialFill),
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
    received: Option<Instant>,
    first_fill_sent: bool,
    pending_start: Option<Instant>,
    step: Option<u64>,
    terminal: bool,
    pending_responses: usize,
    replies: HashMap<String, ReplyTiming>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DmaOrderSummary {
    pub forward_us: Option<u64>,
    pub ack_return_us: Option<u64>,
    pub fill_return_us: Option<u64>,
    pub matched: bool,
}

#[derive(Debug)]
pub(super) struct DmaTracker {
    capacity: usize,
    orders: HashMap<String, OrderTiming>,
    completed: HashSet<String>,
    completed_order: VecDeque<String>,
    response_count: usize,
    record_per_order: bool,
    per_order: HashMap<String, DmaOrderSummary>,
    forward: PathTiming,
    ack: PathTiming,
    fill: PathTiming,
    partial: PathTiming,
    full: PathTiming,
    combined: PathTiming,
    broker_ack: Histogram<u64>,
    broker_first: Histogram<u64>,
    broker_full: Histogram<u64>,
    pending: Option<Histogram<u64>>,
    start: Instant,
    submitted: u64,
    matched: u64,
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
            record_per_order: false,
            per_order: HashMap::new(),
            forward: PathTiming::new()?,
            ack: PathTiming::new()?,
            fill: PathTiming::new()?,
            partial: PathTiming::new()?,
            full: PathTiming::new()?,
            combined: PathTiming::new()?,
            broker_ack: new_hist()?,
            broker_first: new_hist()?,
            broker_full: new_hist()?,
            pending: None,
            start: Instant::now(),
            submitted: 0,
            matched: 0,
            diagnostics: DmaDiagnostics::default(),
        })
    }

    pub fn start(&mut self, start: Instant, pending: bool) -> crate::Result<()> {
        self.start = start;
        self.pending = pending.then(new_hist).transpose()?;
        Ok(())
    }

    pub fn enable_per_order(&mut self) {
        self.record_per_order = true;
    }

    pub fn order_summary(&self, id: &str) -> Option<&DmaOrderSummary> {
        self.per_order.get(id)
    }

    pub fn pending_new(&mut self, id: &str, at: Instant) {
        if let (Some(hist), Some(order)) = (&mut self.pending, self.orders.get_mut(id))
            && let Some(start) = order.pending_start.take()
            && let Some(elapsed) = at.checked_duration_since(start)
        {
            record(hist, elapsed);
        }
    }

    fn valid_id(&mut self, id: &str) -> bool {
        if id.is_empty() || id.len() > ID_BYTES_MAX {
            self.diagnostics.invalid_ids += 1;
            return false;
        }
        true
    }

    pub fn order_sent(&mut self, id: &str, at: Instant, warmup: bool, step: Option<u64>) {
        self.submitted += 1;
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
                    received: None,
                    step,
                    first_fill_sent: false,
                    pending_start: (self.pending.is_some() && !warmup).then_some(at),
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
        if order.received.is_some() {
            self.diagnostics.duplicate_events += 1;
            return;
        }
        order.received = Some(at);
        if let Some(elapsed) = at.checked_duration_since(order.sent) {
            self.matched += 1;
            if self.record_per_order {
                let entry = self.per_order.entry(id.into()).or_default();
                entry.forward_us = Some(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
                entry.matched = true;
            }
            if !order.warmup {
                self.forward.record(elapsed, at, self.start, order.step);
            }
        } else {
            self.diagnostics.invalid_timestamps += 1;
        }
    }

    pub fn response_sent(&mut self, id: &str, exec: &str, kind: ReplyKind, at: Instant) {
        self.submitted += 1;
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
            if let Some(received) = order.received
                && !order.warmup
                && received >= order.sent
            {
                if let Some(elapsed) = at.checked_duration_since(received) {
                    if kind == ReplyKind::Ack {
                        record(&mut self.broker_ack, elapsed);
                    } else {
                        if !order.first_fill_sent {
                            record(&mut self.broker_first, elapsed);
                            order.first_fill_sent = true;
                        }
                        if kind == ReplyKind::FullFill {
                            record(&mut self.broker_full, elapsed);
                        }
                    }
                } else {
                    self.diagnostics.invalid_timestamps += 1;
                }
            }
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

    #[allow(clippy::too_many_lines)]
    pub fn response_received(
        &mut self,
        id: &str,
        exec: &str,
        kind: Option<ReplyKind>,
        at: Instant,
        terminal: bool,
    ) -> bool {
        let mut matched = false;
        if kind.is_none() && !terminal {
            return false;
        }
        if !self.valid_id(id) {
            return false;
        }
        if kind.is_some() && !self.valid_id(exec) {
            return false;
        }
        let Some(order) = self.orders.get_mut(id) else {
            if self.completed.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else if kind.is_some() {
                self.diagnostics.unmatched_response_receives += 1;
            }
            return false;
        };
        order.terminal |= terminal;
        if let Some(kind) = kind {
            match order.replies.get_mut(exec) {
                Some(reply) if reply.kind == kind && !reply.received => {
                    reply.received = true;
                    order.pending_responses -= 1;
                    if let Some(elapsed) = at.checked_duration_since(reply.sent) {
                        self.matched += 1;
                        matched = true;
                        if self.record_per_order {
                            let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                            let entry = self.per_order.entry(id.into()).or_default();
                            entry.matched = true;
                            if kind == ReplyKind::Ack {
                                entry.ack_return_us = Some(us);
                            } else {
                                entry.fill_return_us = Some(us);
                            }
                        }
                        if !order.warmup {
                            let step = order.step;
                            if kind == ReplyKind::Ack {
                                self.ack.record(elapsed, at, self.start, step);
                                if let Some(received) = order.received
                                    && received <= reply.sent
                                    && let Some(forward) =
                                        received.checked_duration_since(order.sent)
                                {
                                    self.combined
                                        .record(forward + elapsed, at, self.start, step);
                                }
                            } else {
                                self.fill.record(elapsed, at, self.start, step);
                                let split = if kind == ReplyKind::FullFill {
                                    &mut self.full
                                } else {
                                    &mut self.partial
                                };
                                split.record(elapsed, at, self.start, step);
                            }
                        }
                    } else {
                        self.diagnostics.invalid_timestamps += 1;
                    }
                }
                Some(reply) if reply.received => self.diagnostics.duplicate_events += 1,
                _ => self.diagnostics.unmatched_response_receives += 1,
            }
        }
        if order.terminal && order.received.is_some() && order.pending_responses == 0 {
            self.retire(id);
        }
        matched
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
            order_forward: (&self.forward.total).into(),
            ack_return: (&self.ack.total).into(),
            fill_return: (&self.fill.total).into(),
            partial_fill_return: (&self.partial.total).into(),
            full_fill_return: (&self.full.total).into(),
            combined_ack: (&self.combined.total).into(),
            broker_ack: (&self.broker_ack).into(),
            broker_first_fill: (&self.broker_first).into(),
            broker_full_fill: (&self.broker_full).into(),
            pending_new: self.pending.as_ref().map(Into::into),
        }
    }

    pub fn report(&self) -> DmaReport {
        let mut diagnostics = self.diagnostics.clone();
        diagnostics.unmatched_order_sends += self
            .orders
            .values()
            .filter(|order| order.received.is_none())
            .count() as u64;
        diagnostics.unmatched_response_sends += self
            .orders
            .values()
            .map(|order| order.pending_responses as u64)
            .sum::<u64>();
        DmaReport {
            order_forward: extract_quantiles(&self.forward.total),
            ack_return: extract_quantiles(&self.ack.total),
            fill_return: extract_quantiles(&self.fill.total),
            partial_fill_return: extract_quantiles(&self.partial.total),
            full_fill_return: extract_quantiles(&self.full.total),
            combined_ack: extract_quantiles(&self.combined.total),
            broker_ack: extract_quantiles(&self.broker_ack),
            broker_first_fill: extract_quantiles(&self.broker_first),
            broker_full_fill: extract_quantiles(&self.broker_full),
            pending_new: self.pending.as_ref().map(extract_quantiles),
            charts: vec![
                self.forward.chart("Order forward"),
                self.ack.chart("Ack return"),
                self.fill.chart("Fill return"),
                self.partial.chart("Partial fill return"),
                self.full.chart("Full fill return"),
                self.combined.chart("Forward + Ack return"),
            ],
            submitted: self.submitted,
            matched: self.matched,
            diagnostics,
            ..DmaReport::default()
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
        tracker.order_sent("N1", t, false, None);
        tracker.order_received("N1", t + Duration::from_micros(10));
        tracker.response_sent("N1", "ACK1", ReplyKind::Ack, t + Duration::from_millis(2));
        tracker.response_received(
            "N1",
            "ACK1",
            Some(ReplyKind::Ack),
            t + Duration::from_micros(2020),
            false,
        );
        tracker.response_sent(
            "N1",
            "FILL1",
            ReplyKind::PartialFill,
            t + Duration::from_millis(3),
        );
        tracker.response_received(
            "N1",
            "FILL1",
            Some(ReplyKind::PartialFill),
            t + Duration::from_micros(3030),
            false,
        );
        tracker.response_sent(
            "N1",
            "FILL2",
            ReplyKind::FullFill,
            t + Duration::from_millis(4),
        );
        tracker.response_received(
            "N1",
            "FILL2",
            Some(ReplyKind::FullFill),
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
        assert_eq!(report.broker_ack.min_us, 1990);
        assert_eq!(report.partial_fill_return.min_us, 30);
        assert_eq!(report.full_fill_return.min_us, 40);
        assert_eq!(report.combined_ack.min_us, 30);
        assert_eq!(report.broker_first_fill.min_us, 2990);
        assert_eq!(report.broker_full_fill.min_us, 3990);
        assert_eq!(report.fill_return.max_us, 40);
        assert_eq!(report.diagnostics.unmatched_order_sends, 0);
        assert_eq!(report.diagnostics.unmatched_response_sends, 0);
        assert!(!report.diagnostics.has_errors());
    }

    #[test]
    fn pending_new_is_optional_and_independent_of_forwarding_and_ack() {
        let t = Instant::now();
        for enabled in [true, false] {
            let mut tracker = DmaTracker::new(4).unwrap();
            tracker.start(t, enabled).unwrap();
            tracker.order_sent("N", t, false, Some(1));
            tracker.pending_new("N", t + Duration::from_micros(5));
            tracker.pending_new("N", t + Duration::from_micros(7));
            tracker.order_received("N", t + Duration::from_micros(80));
            tracker.response_sent("N", "A", ReplyKind::Ack, t + Duration::from_micros(180));
            tracker.response_received(
                "N",
                "A",
                Some(ReplyKind::Ack),
                t + Duration::from_micros(200),
                false,
            );
            tracker.order_sent("B", t, false, Some(2));
            tracker.order_received("B", t + Duration::from_micros(20));
            tracker.response_sent("B", "B1", ReplyKind::Ack, t + Duration::from_secs(1));
            tracker.response_received(
                "B",
                "B1",
                Some(ReplyKind::Ack),
                t + Duration::from_micros(1_000_080),
                false,
            );
            let r = tracker.report();
            assert_eq!(
                r.pending_new.map(|q| (q.count, q.max_us)),
                enabled.then_some((1, 5))
            );
            assert_eq!((r.matched, r.submitted), (4, 4));
            assert_eq!(r.ack_return.count, 2);
            assert_eq!((r.combined_ack.min_us, r.combined_ack.max_us), (100, 100));
            assert_eq!(r.broker_ack.min_us, 100);
            assert_eq!(r.charts[1].seconds[1].index, 1);
            assert_eq!(r.charts[1].steps[1].p99_us, 80);
            assert!(!r.diagnostics.has_errors());
        }
    }

    #[test]
    fn warmup_excludes_all_three_dma_histograms() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(4).unwrap();
        tracker.order_sent("N1", t, true, None);
        tracker.order_received("N1", t + Duration::from_micros(10));
        tracker.response_sent(
            "N1",
            "F1",
            ReplyKind::FullFill,
            t + Duration::from_micros(20),
        );
        tracker.response_received(
            "N1",
            "F1",
            Some(ReplyKind::FullFill),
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
        tracker.order_sent("CLIENT-ID", t, false, None);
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
        tracker.order_sent("N1", t, false, None);
        tracker.order_sent("N1", t, false, None);
        tracker.order_received("N1", t);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A1", ReplyKind::Ack, t);
        tracker.response_sent("N1", "A1", ReplyKind::Ack, t);
        tracker.response_received("N1", "A1", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "A1", Some(ReplyKind::Ack), t, false);
        tracker.response_sent("N1", "F1", ReplyKind::FullFill, t);
        tracker.response_received("N1", "F1", Some(ReplyKind::FullFill), t, true);
        tracker.response_received("N1", "F1", Some(ReplyKind::FullFill), t, true);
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
            tracker.order_sent("N1", t, false, None);
            tracker.order_received("N1", t);
            let replies = [
                ("A", ReplyKind::Ack),
                ("P", ReplyKind::PartialFill),
                ("F", ReplyKind::FullFill),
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
            tracker.order_sent(order, t, false, None);
            tracker.order_received(order, t);
            tracker.response_sent(order, "EX-1", ReplyKind::FullFill, t);
            tracker.response_received(
                order,
                "EX-1",
                Some(ReplyKind::FullFill),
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
        tracker.order_sent("N1", t, false, None);
        tracker.order_sent("N2", t, false, None);
        tracker.order_sent("N3", t, false, None);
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
        tracker.order_sent("N1", t, false, None);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A", ReplyKind::Ack, t);
        tracker.response_sent("N1", "F", ReplyKind::FullFill, t);
        tracker.response_sent("N1", "OVERFLOW", ReplyKind::FullFill, t);
        tracker.response_received("N1", "A", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "F", Some(ReplyKind::FullFill), t, true);
        for index in 2..10 {
            let id = format!("N{index}");
            tracker.order_sent(&id, t, false, None);
            tracker.order_received(&id, t);
            tracker.response_sent(&id, "F", ReplyKind::FullFill, t);
            tracker.response_received(&id, "F", Some(ReplyKind::FullFill), t, true);
        }
        assert_eq!(tracker.report().fill_return.count, 9);
        assert_eq!(tracker.report().diagnostics.capacity_exceeded, 1);
        assert!(tracker.orders.is_empty());
        assert_eq!(tracker.response_count, 0);
        assert_eq!(tracker.completed.len(), 2);
        assert_eq!(tracker.completed_order.len(), 2);
        tracker.response_received("N1", "F", Some(ReplyKind::FullFill), t, true);
        assert_eq!(tracker.report().fill_return.count, 9);
        assert_eq!(tracker.report().diagnostics.unmatched_response_receives, 1);
    }

    #[test]
    fn missing_ids_and_invalid_time_order_are_reported() {
        let mut tracker = DmaTracker::new(4).unwrap();
        let t = Instant::now();
        tracker.order_sent("", t, false, None);
        tracker.order_sent(&"X".repeat(ID_BYTES_MAX + 1), t, false, None);
        tracker.order_sent("N1", t + Duration::from_micros(10), false, None);
        tracker.order_received("N1", t);
        tracker.response_sent("N1", "A", ReplyKind::Ack, t + Duration::from_micros(10));
        tracker.response_received("N1", "", Some(ReplyKind::Ack), t, false);
        tracker.response_received("N1", "A", Some(ReplyKind::FullFill), t, false);
        tracker.response_received("N1", "A", Some(ReplyKind::Ack), t, false);
        let report = tracker.report();
        assert!(report.latencies().iter().all(|(_, q)| q.count == 0));
        assert_eq!(report.diagnostics.invalid_ids, 3);
        assert_eq!(report.diagnostics.invalid_timestamps, 2);
        assert_eq!(report.diagnostics.unmatched_response_receives, 1);
    }
}
