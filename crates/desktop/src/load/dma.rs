use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::dma_chart::{DmaChart, PathTiming};
use super::metrics::{Quantiles, extract_quantiles};

pub(super) const DMA_CAPACITY: usize = 65_536;
const ID_BYTES_MAX: usize = 128;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DmaDiagnostics {
    pub unmatched_order_sends: u64,
    pub unmatched_order_receives: u64,
    pub unmatched_response_sends: u64,
    pub unmatched_response_receives: u64,
    pub duplicate_events: u64,
    pub capacity_exceeded: u64,
    pub invalid_ids: u64,
    pub invalid_timestamps: u64,
    pub translated_order_matches: u64,
    pub translated_response_matches: u64,
    pub oms_rejected_orders: u64,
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

    pub fn has_translations(&self) -> bool {
        self.translated_order_matches > 0 || self.translated_response_matches > 0
    }

    pub fn summary(&self) -> String {
        let mut out = format!(
            "Unmatched order send/receive: {}/{}; unmatched response send/receive: {}/{}; duplicate events: {}; capacity exceeded: {}; invalid IDs: {}; invalid timestamps: {}.",
            self.unmatched_order_sends,
            self.unmatched_order_receives,
            self.unmatched_response_sends,
            self.unmatched_response_receives,
            self.duplicate_events,
            self.capacity_exceeded,
            self.invalid_ids,
            self.invalid_timestamps,
        );
        if self.has_translations() {
            use std::fmt::Write as _;
            let _ = write!(
                out,
                " OMS ID-translated matches (order/response): {}/{}.",
                self.translated_order_matches, self.translated_response_matches
            );
        }
        if self.oms_rejected_orders > 0 {
            use std::fmt::Write as _;
            let _ = write!(
                out,
                " OMS pre-broker rejects: {}.",
                self.oms_rejected_orders
            );
        }
        out
    }
}

const FORWARD_CHART: &str = "Order forward";
const ACK_CHART: &str = "Ack return";
const FILL_CHART: &str = "Fill return";
const COMBINED_CHART: &str = "Forward + Ack return";

impl DmaReport {
    /// DMA p99 of each path for orders sent in one ladder step.
    pub(super) fn step_p99(&self, step_index: usize) -> super::capacity::StepDma {
        let p99 = |name: &str| {
            self.charts
                .iter()
                .find(|c| c.name == name)?
                .steps
                .iter()
                .find(|p| p.index == step_index as u64)
                .map(|p| p.p99_us)
        };
        super::capacity::StepDma {
            forward_p99_us: p99(FORWARD_CHART),
            ack_return_p99_us: p99(ACK_CHART),
            fill_return_p99_us: p99(FILL_CHART),
            combined_p99_us: p99(COMBINED_CHART),
        }
    }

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
            b"" => match status {
                b"0" => Some(Self::Ack),
                b"1" => Some(Self::PartialFill),
                b"2" => Some(Self::FullFill),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct OrderSignature {
    symbol: String,
    side: String,
    qty: u64,
    price_e4: Option<i64>,
}

impl OrderSignature {
    pub fn new(symbol: &str, side: &str, qty: u64, price: Option<&str>) -> Self {
        let price_e4 = price
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| {
                #[allow(clippy::cast_possible_truncation)]
                let scaled = (v * 10_000.0).round() as i64;
                scaled
            });
        Self {
            symbol: symbol.trim().to_owned(),
            side: side.trim().to_owned(),
            qty,
            price_e4,
        }
    }

    fn base_key(&self) -> (String, String, u64) {
        (self.symbol.clone(), self.side.clone(), self.qty)
    }
}

#[derive(Debug)]
struct ReplyTiming {
    sent: Instant,
    kind: ReplyKind,
    last_qty: u64,
    received: bool,
}

#[derive(Debug)]
struct OrderTiming {
    sent: Instant,
    warmup: bool,
    received: Option<Instant>,
    street_cl_ord_id: Option<String>,
    first_fill_sent: bool,
    pending_start: Option<Instant>,
    step: Option<u64>,
    terminal: bool,
    pending_responses: usize,
    replies: HashMap<String, ReplyTiming>,
    reply_order: VecDeque<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DmaOrderSummary {
    pub forward_us: Option<u64>,
    pub ack_return_us: Option<u64>,
    pub fill_return_us: Option<u64>,
    pub matched: bool,
    pub translated: bool,
    pub broker_cl_ord_id: Option<String>,
}

#[derive(Debug)]
pub(super) struct DmaTracker {
    capacity: usize,
    orders: HashMap<String, OrderTiming>,
    street_to_client: HashMap<String, String>,
    pending_by_sig: HashMap<OrderSignature, VecDeque<String>>,
    pending_by_base: HashMap<(String, String, u64), VecDeque<String>>,
    pending_sig_entries: usize,
    completed: HashSet<String>,
    completed_order: VecDeque<String>,
    completed_street: HashSet<String>,
    completed_street_order: VecDeque<String>,
    response_count: usize,
    record_per_order: bool,
    per_order: HashMap<String, DmaOrderSummary>,
    collector: super::interval::Collector,
    forward: PathTiming,
    ack: PathTiming,
    fill: PathTiming,
    partial: PathTiming,
    full: PathTiming,
    combined: PathTiming,
    broker_ack: PathTiming,
    broker_first: PathTiming,
    broker_full: PathTiming,
    pending: Option<PathTiming>,
    start: Instant,
    submitted: u64,
    matched: u64,
    diagnostics: DmaDiagnostics,
}

impl DmaTracker {
    pub fn new(capacity: usize) -> crate::Result<Self> {
        assert!(capacity > 0);
        let collector = super::interval::Collector::new(super::interval::BUDGET / 2)?;
        Ok(Self {
            capacity,
            orders: HashMap::new(),
            street_to_client: HashMap::new(),
            pending_by_sig: HashMap::new(),
            pending_by_base: HashMap::new(),
            pending_sig_entries: 0,
            completed: HashSet::new(),
            completed_order: VecDeque::new(),
            completed_street: HashSet::new(),
            completed_street_order: VecDeque::new(),
            response_count: 0,
            record_per_order: false,
            per_order: HashMap::new(),
            forward: PathTiming::new(&collector, true)?,
            ack: PathTiming::new(&collector, true)?,
            fill: PathTiming::new(&collector, true)?,
            partial: PathTiming::new(&collector, true)?,
            full: PathTiming::new(&collector, true)?,
            combined: PathTiming::new(&collector, true)?,
            broker_ack: PathTiming::new(&collector, false)?,
            broker_first: PathTiming::new(&collector, false)?,
            broker_full: PathTiming::new(&collector, false)?,
            collector,
            pending: None,
            start: Instant::now(),
            submitted: 0,
            matched: 0,
            diagnostics: DmaDiagnostics::default(),
        })
    }

    pub fn start(&mut self, start: Instant, pending: bool) -> crate::Result<()> {
        self.start = start;
        self.pending = pending
            .then(|| PathTiming::new(&self.collector, false))
            .transpose()?;
        Ok(())
    }

    pub fn enable_per_order(&mut self) {
        self.record_per_order = true;
    }

    pub fn order_summary(&self, id: &str) -> Option<&DmaOrderSummary> {
        self.per_order.get(id)
    }

    /// DMA p99 of each path for orders sent in one ladder step (1-based), from the live data.
    pub(super) fn step_p99(&self, step: u64) -> super::capacity::StepDma {
        super::capacity::StepDma {
            forward_p99_us: self.forward.step_p99(step),
            ack_return_p99_us: self.ack.step_p99(step),
            fill_return_p99_us: self.fill.step_p99(step),
            combined_p99_us: self.combined.step_p99(step),
        }
    }

    /// Client order IDs that start with `prefix`, were sent in `step` (1-based), and still
    /// have a DMA hop in flight: not yet seen at the broker, or a broker reply not yet received.
    pub(super) fn step_in_flight<'a>(
        &'a self,
        step: u64,
        prefix: &'a str,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.orders.iter().filter_map(move |(id, o)| {
            (o.step == Some(step)
                && id.starts_with(prefix)
                && (o.received.is_none() || o.pending_responses > 0))
                .then_some(id.as_str())
        })
    }

    pub fn pending_new(&mut self, id: &str, at: Instant) {
        if let (Some(hist), Some(order)) = (&mut self.pending, self.orders.get_mut(id))
            && let Some(start) = order.pending_start.take()
            && let Some(elapsed) = at.checked_duration_since(start)
        {
            hist.record(elapsed, at, self.start, None);
        }
    }

    fn valid_id(&mut self, id: &str) -> bool {
        if id.is_empty() || id.len() > ID_BYTES_MAX {
            self.diagnostics.invalid_ids += 1;
            return false;
        }
        true
    }

    #[cfg(test)]
    pub fn order_sent(&mut self, id: &str, at: Instant, warmup: bool, step: Option<u64>) {
        self.order_sent_with_meta(id, at, warmup, step, None);
    }

    pub fn order_sent_with_meta(
        &mut self,
        id: &str,
        at: Instant,
        warmup: bool,
        step: Option<u64>,
        signature: Option<OrderSignature>,
    ) {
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
                    street_cl_ord_id: None,
                    step,
                    first_fill_sent: false,
                    pending_start: (self.pending.is_some() && !warmup).then_some(at),
                    terminal: false,
                    pending_responses: 0,
                    replies: HashMap::new(),
                    reply_order: VecDeque::new(),
                },
            );
            if let Some(sig) = signature {
                if self.pending_sig_entries >= self.capacity.saturating_mul(2) {
                    self.prune_pending_sigs();
                }
                let base = sig.base_key();
                self.pending_by_sig
                    .entry(sig)
                    .or_default()
                    .push_back(id.into());
                self.pending_by_base
                    .entry(base)
                    .or_default()
                    .push_back(id.into());
                self.pending_sig_entries += 1;
            }
        }
    }

    #[cfg(test)]
    pub fn order_received(&mut self, id: &str, at: Instant) {
        let _ = self.order_received_with_meta(id, at, &[], None);
    }

    fn prune_pending_sigs(&mut self) {
        let orders = &self.orders;
        self.pending_by_sig.retain(|_, q| {
            q.retain(|id| orders.get(id).is_some_and(|o| o.received.is_none()));
            !q.is_empty()
        });
        self.pending_by_base.retain(|_, q| {
            q.retain(|id| orders.get(id).is_some_and(|o| o.received.is_none()));
            !q.is_empty()
        });
        self.pending_sig_entries = self.pending_by_sig.values().map(VecDeque::len).sum();
    }

    fn pop_pending_by_sig(&mut self, sig: &OrderSignature, at: Instant) -> Option<String> {
        let queue = self.pending_by_sig.get_mut(sig)?;
        while let Some(candidate) = queue.pop_front() {
            if let Some(order) = self.orders.get(&candidate)
                && order.received.is_none()
                && order.sent <= at
            {
                if queue.is_empty() {
                    self.pending_by_sig.remove(sig);
                }
                return Some(candidate);
            }
        }
        self.pending_by_sig.remove(sig);
        None
    }

    fn pop_pending_by_base(&mut self, base: &(String, String, u64), at: Instant) -> Option<String> {
        let queue = self.pending_by_base.get_mut(base)?;
        while let Some(candidate) = queue.pop_front() {
            if let Some(order) = self.orders.get(&candidate)
                && order.received.is_none()
                && order.sent <= at
            {
                if queue.is_empty() {
                    self.pending_by_base.remove(base);
                }
                return Some(candidate);
            }
        }
        self.pending_by_base.remove(base);
        None
    }

    pub fn order_received_with_meta(
        &mut self,
        id: &str,
        at: Instant,
        secondary_ids: &[&str],
        signature: Option<&OrderSignature>,
    ) -> bool {
        if !self.valid_id(id) {
            return false;
        }
        let (client_id, translated): (String, bool) = if self.orders.contains_key(id) {
            (id.into(), false)
        } else if let Some(existing) = self.street_to_client.get(id) {
            (existing.clone(), false)
        } else if self.completed.contains(id) || self.completed_street.contains(id) {
            self.diagnostics.duplicate_events += 1;
            return false;
        } else if let Some(&alt) = secondary_ids
            .iter()
            .find(|&&alt| !alt.is_empty() && self.orders.contains_key(alt))
        {
            (alt.into(), true)
        } else if let Some(sig) = signature {
            let base = sig.base_key();
            if let Some(cid) = self
                .pop_pending_by_sig(sig, at)
                .or_else(|| self.pop_pending_by_base(&base, at))
            {
                (cid, true)
            } else {
                self.diagnostics.unmatched_order_receives += 1;
                return false;
            }
        } else {
            self.diagnostics.unmatched_order_receives += 1;
            return false;
        };

        let Some(order) = self.orders.get_mut(&client_id) else {
            self.diagnostics.unmatched_order_receives += 1;
            return false;
        };
        if order.received.is_some() {
            self.diagnostics.duplicate_events += 1;
            return false;
        }
        order.received = Some(at);
        if translated {
            order.street_cl_ord_id = Some(id.into());
            self.street_to_client.insert(id.into(), client_id.clone());
            self.diagnostics.translated_order_matches += 1;
        }
        if let Some(elapsed) = at.checked_duration_since(order.sent) {
            self.matched += 1;
            if self.record_per_order {
                let entry = self.per_order.entry(client_id).or_default();
                entry.forward_us = Some(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
                entry.matched = true;
                if translated {
                    entry.translated = true;
                    entry.broker_cl_ord_id = Some(id.into());
                }
            }
            if !order.warmup {
                self.forward.record(elapsed, at, self.start, order.step);
            }
            true
        } else {
            self.diagnostics.invalid_timestamps += 1;
            false
        }
    }

    #[cfg(test)]
    pub fn response_sent(&mut self, id: &str, exec: &str, kind: ReplyKind, at: Instant) {
        self.response_sent_with_qty(id, exec, kind, 0, at);
    }

    pub fn response_sent_with_qty(
        &mut self,
        id: &str,
        exec: &str,
        kind: ReplyKind,
        last_qty: u64,
        at: Instant,
    ) {
        self.submitted += 1;
        if !self.valid_id(id) || !self.valid_id(exec) {
            return;
        }
        let client_key = if self.orders.contains_key(id) {
            std::borrow::Cow::Borrowed(id)
        } else if let Some(mapped) = self.street_to_client.get(id) {
            std::borrow::Cow::Owned(mapped.clone())
        } else {
            if self.completed.contains(id) || self.completed_street.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else {
                self.diagnostics.unmatched_response_sends += 1;
            }
            return;
        };
        let Some(order) = self.orders.get_mut(client_key.as_ref()) else {
            self.diagnostics.unmatched_response_sends += 1;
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
                        self.broker_ack.record(elapsed, at, self.start, None);
                    } else {
                        if !order.first_fill_sent {
                            self.broker_first.record(elapsed, at, self.start, None);
                            order.first_fill_sent = true;
                        }
                        if kind == ReplyKind::FullFill {
                            self.broker_full.record(elapsed, at, self.start, None);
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
                    last_qty,
                    received: false,
                },
            );
            order.reply_order.push_back(exec.into());
            order.pending_responses += 1;
            self.response_count += 1;
        }
    }

    #[cfg(test)]
    pub fn response_received(
        &mut self,
        id: &str,
        exec: &str,
        kind: Option<ReplyKind>,
        at: Instant,
        terminal: bool,
    ) -> bool {
        self.response_received_inner(id, exec, None, kind, 0, at, terminal, false)
            .is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn response_received_with_meta(
        &mut self,
        id: &str,
        exec: &str,
        secondary_exec: Option<&str>,
        kind: Option<ReplyKind>,
        last_qty: u64,
        at: Instant,
        terminal: bool,
    ) -> Option<ReplyKind> {
        self.response_received_inner(id, exec, secondary_exec, kind, last_qty, at, terminal, true)
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn response_received_inner(
        &mut self,
        id: &str,
        exec: &str,
        secondary_exec: Option<&str>,
        kind: Option<ReplyKind>,
        last_qty: u64,
        at: Instant,
        terminal: bool,
        allow_translation: bool,
    ) -> Option<ReplyKind> {
        let mut matched_kind = None;
        if kind.is_none() && !terminal {
            return None;
        }
        if !self.valid_id(id) {
            return None;
        }
        if kind.is_some() && !allow_translation && !self.valid_id(exec) {
            return None;
        }
        let Some(order) = self.orders.get_mut(id) else {
            if self.completed.contains(id) {
                self.diagnostics.duplicate_events += 1;
            } else if kind.is_some() {
                self.diagnostics.unmatched_response_receives += 1;
            }
            return None;
        };
        order.terminal |= terminal;
        // An OMS risk/validation reject before routing to the broker closes the order cleanly.
        if terminal && kind.is_none() && order.received.is_none() && order.pending_responses == 0 {
            self.diagnostics.oms_rejected_orders += 1;
            self.retire(id);
            return None;
        }
        if let Some(kind) = kind {
            let mut translated = false;
            let resolved_key: Option<String> = if let Some(reply) = order.replies.get(exec) {
                if reply.kind == kind && !reply.received {
                    Some(exec.into())
                } else if reply.received {
                    self.diagnostics.duplicate_events += 1;
                    None
                } else {
                    self.diagnostics.unmatched_response_receives += 1;
                    None
                }
            } else if let Some(sec) = secondary_exec
                && !sec.is_empty()
                && let Some(reply) = order.replies.get(sec)
            {
                if reply.kind == kind && !reply.received {
                    translated = true;
                    Some(sec.into())
                } else if reply.received {
                    self.diagnostics.duplicate_events += 1;
                    None
                } else {
                    self.diagnostics.unmatched_response_receives += 1;
                    None
                }
            } else if allow_translation {
                // Real OMSs often generate their own client-side ExecID (tag 17).
                // Match FIFO within the same order by ReplyKind (preferring exact last_qty for fills).
                let qty_match = if last_qty > 0 && kind != ReplyKind::Ack {
                    order.reply_order.iter().find(|k| {
                        order.replies.get(*k).is_some_and(|r| {
                            !r.received && r.kind == kind && r.last_qty == last_qty && r.sent <= at
                        })
                    })
                } else {
                    None
                };
                let kind_match = qty_match.or_else(|| {
                    order.reply_order.iter().find(|k| {
                        order
                            .replies
                            .get(*k)
                            .is_some_and(|r| !r.received && r.kind == kind && r.sent <= at)
                    })
                });
                if let Some(k) = kind_match {
                    translated = true;
                    Some(k.clone())
                } else {
                    self.diagnostics.unmatched_response_receives += 1;
                    None
                }
            } else {
                self.diagnostics.unmatched_response_receives += 1;
                None
            };

            if let Some(key) = resolved_key
                && let Some(reply) = order.replies.get_mut(&key)
            {
                reply.received = true;
                order.pending_responses -= 1;
                if translated {
                    self.diagnostics.translated_response_matches += 1;
                }
                if let Some(elapsed) = at.checked_duration_since(reply.sent) {
                    self.matched += 1;
                    matched_kind = Some(kind);
                    if self.record_per_order {
                        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                        let entry = self.per_order.entry(id.into()).or_default();
                        entry.matched = true;
                        if translated {
                            entry.translated = true;
                        }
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
                                && let Some(forward) = received.checked_duration_since(order.sent)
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
        }
        if order.terminal && order.received.is_some() && order.pending_responses == 0 {
            self.retire(id);
        }
        matched_kind
    }

    fn retire(&mut self, id: &str) {
        if let Some(order) = self.orders.remove(id) {
            self.response_count -= order.replies.len();
            if let Some(street_id) = order.street_cl_ord_id {
                self.street_to_client.remove(&street_id);
                if self.completed_street_order.len() == self.capacity
                    && let Some(old) = self.completed_street_order.pop_front()
                {
                    self.completed_street.remove(&old);
                }
                self.completed_street.insert(street_id.clone());
                self.completed_street_order.push_back(street_id);
            }
            if self.completed_order.len() == self.capacity
                && let Some(old) = self.completed_order.pop_front()
            {
                self.completed.remove(&old);
            }
            self.completed.insert(id.into());
            self.completed_order.push_back(id.into());
            if self.orders.is_empty() {
                self.pending_by_sig.clear();
                self.pending_by_base.clear();
                self.pending_sig_entries = 0;
            }
        }
    }

    pub(super) fn take_intervals(&mut self) -> Option<super::interval::Series> {
        let mut series = super::interval::Series::new();
        for (name, path) in [
            ("order_forward", &mut self.forward),
            ("ack_return", &mut self.ack),
            ("fill_return", &mut self.fill),
            ("partial_fill_return", &mut self.partial),
            ("full_fill_return", &mut self.full),
            ("combined_ack", &mut self.combined),
            ("broker_ack", &mut self.broker_ack),
            ("broker_first_fill", &mut self.broker_first),
            ("broker_full_fill", &mut self.broker_full),
        ] {
            if !path.total.is_empty() {
                series.insert(name.into(), path.take_intervals()?);
            }
        }
        if let Some(path) = &mut self.pending {
            series.insert("pending_new".into(), path.take_intervals()?);
        }
        Some(series)
    }

    pub(super) fn measurements(&self) -> super::measurements::DmaData {
        super::measurements::DmaData {
            order_forward: (&self.forward.total).into(),
            ack_return: (&self.ack.total).into(),
            fill_return: (&self.fill.total).into(),
            partial_fill_return: (&self.partial.total).into(),
            full_fill_return: (&self.full.total).into(),
            combined_ack: (&self.combined.total).into(),
            broker_ack: (&self.broker_ack.total).into(),
            broker_first_fill: (&self.broker_first.total).into(),
            broker_full_fill: (&self.broker_full.total).into(),
            pending_new: self.pending.as_ref().map(|p| (&p.total).into()),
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
            broker_ack: extract_quantiles(&self.broker_ack.total),
            broker_first_fill: extract_quantiles(&self.broker_first.total),
            broker_full_fill: extract_quantiles(&self.broker_full.total),
            pending_new: self.pending.as_ref().map(|p| extract_quantiles(&p.total)),
            charts: vec![
                self.forward.chart(FORWARD_CHART),
                self.ack.chart(ACK_CHART),
                self.fill.chart(FILL_CHART),
                self.partial.chart("Partial fill return"),
                self.full.chart("Full fill return"),
                self.combined.chart(COMBINED_CHART),
            ],
            submitted: self.submitted,
            matched: self.matched,
            diagnostics,
            ..DmaReport::default()
        }
    }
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
    fn step_p99_reads_each_path_by_send_step_and_marks_missing_samples() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(4).unwrap();
        tracker.start(t, false).unwrap();
        for (id, step, forward_us) in [("A", 1, 30), ("B", 2, 90)] {
            tracker.order_sent(id, t, false, Some(step));
            tracker.order_received(id, t + Duration::from_micros(forward_us));
        }
        tracker.response_sent("A", "A1", ReplyKind::Ack, t + Duration::from_micros(100));
        tracker.response_received(
            "A",
            "A1",
            Some(ReplyKind::Ack),
            t + Duration::from_micros(150),
            false,
        );
        let r = tracker.report();
        assert_eq!(
            r.step_p99(1),
            crate::load::capacity::StepDma {
                forward_p99_us: Some(30),
                ack_return_p99_us: Some(50),
                fill_return_p99_us: None,
                combined_p99_us: Some(80),
            }
        );
        let late = r.step_p99(2);
        assert_eq!(
            (late.forward_p99_us, late.ack_return_p99_us),
            (Some(90), None)
        );
        assert_eq!(r.step_p99(3), crate::load::capacity::StepDma::default());
        for (step, index) in [(1, 1), (2, 2), (3, 3)] {
            assert_eq!(tracker.step_p99(step), r.step_p99(index));
        }
    }

    #[test]
    fn step_in_flight_lists_own_orders_of_the_step_until_every_hop_is_back() {
        let t = Instant::now();
        let mut tracker = DmaTracker::new(8).unwrap();
        for (id, step) in [("L1-a", 1), ("L1-b", 1), ("L2-c", 1), ("L1-d", 2)] {
            tracker.order_sent(id, t, false, Some(step));
        }
        let open = |tr: &DmaTracker| {
            let mut ids: Vec<String> = tr.step_in_flight(1, "L1-").map(str::to_owned).collect();
            ids.sort();
            ids
        };
        assert_eq!(open(&tracker), ["L1-a", "L1-b"]);
        // Seen at the broker and no reply sent yet: no hop in flight.
        tracker.order_received("L1-a", t);
        assert_eq!(open(&tracker), ["L1-b"]);
        // A broker reply on the wire is a hop in flight until the client receives it.
        tracker.response_sent("L1-a", "E1", ReplyKind::Ack, t);
        assert_eq!(open(&tracker), ["L1-a", "L1-b"]);
        tracker.response_received("L1-a", "E1", Some(ReplyKind::Ack), t, false);
        assert_eq!(open(&tracker), ["L1-b"]);
        // An OMS reject before routing retires the order.
        tracker.response_received("L1-b", "R1", None, t, true);
        assert_eq!(open(&tracker), Vec::<String>::new());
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
