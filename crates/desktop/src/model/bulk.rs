//! Bulk Cancel and Replace for the initiator blotter. [`plan`] is pure: it decides, for each
//! targeted order, the one message to send or the reason to skip it. [`message`] builds that
//! message with the single-row builders, so a bulk message equals the single-row message.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fix_codec::UtcMillis;
use serde::{Deserialize, Serialize};

use super::inspect::{BlotterOrder, build_blotter};
use super::multileg::{MultilegAction, MultilegTicket, fresh_multileg_id};
use super::{Order, OrderKind, now};
use crate::dialect::Dialect;
use crate::store::{Entry, Filter, Store};
use crate::transport::{Handle, Send};
use crate::{Result, invalid};

/// OrdStatus codes of an order that is done or waits for an answer.
const CLOSED_OR_PENDING: [&str; 7] = ["2", "3", "4", "8", "C", "6", "E"];

/// An order is eligible when it is open and has no request in flight.
pub fn is_eligible(order: &BlotterOrder) -> bool {
    !CLOSED_OR_PENDING.contains(&order.ord_status.as_str()) && order.pending_request.is_none()
}

/// Eligible orders among `targets`.
pub fn eligible_count(orders: &[BlotterOrder], targets: &BTreeSet<String>) -> usize {
    orders
        .iter()
        .filter(|o| targets.contains(&o.root_cl_ord_id) && is_eligible(o))
        .count()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceMode {
    #[default]
    Absolute,
    Amount,
    Ticks,
    Percent,
}

impl PriceMode {
    pub const ALL: [Self; 4] = [Self::Absolute, Self::Amount, Self::Ticks, Self::Percent];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Absolute => "Absolute",
            Self::Amount => "+/- amount",
            Self::Ticks => "+/- ticks",
            Self::Percent => "+/- %",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QtyMode {
    #[default]
    Absolute,
    Amount,
    Percent,
}

impl QtyMode {
    pub const ALL: [Self; 3] = [Self::Absolute, Self::Amount, Self::Percent];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Absolute => "Absolute",
            Self::Amount => "+/- amount",
            Self::Percent => "+/- %",
        }
    }
}

/// The bulk Replace ticket as typed. An empty field means no change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplaceTicket {
    pub price_mode: PriceMode,
    pub price: String,
    pub qty_mode: QtyMode,
    pub qty: String,
    pub tick: String,
}

impl Default for ReplaceTicket {
    fn default() -> Self {
        Self {
            price_mode: PriceMode::default(),
            price: String::new(),
            qty_mode: QtyMode::default(),
            qty: String::new(),
            tick: "0.01".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkAction {
    Cancel,
    Replace(ReplaceTicket),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkipReason {
    NotEligible,
    Multileg,
    NoLimitPrice,
    PriceNotPositive,
    QtyNotPositive,
    QtyNotAboveCumQty,
    NoChange,
    InvalidNumber,
}

impl SkipReason {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotEligible => "not eligible",
            Self::Multileg => "multileg",
            Self::NoLimitPrice => "no limit price",
            Self::PriceNotPositive => "new price <= 0",
            Self::QtyNotPositive => "new qty <= 0",
            Self::QtyNotAboveCumQty => "new qty <= CumQty",
            Self::NoChange => "no change",
            Self::InvalidNumber => "invalid number",
        }
    }
}

/// The one message of a bulk action for one order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Cancel {
        multileg: bool,
    },
    /// `None` keeps the value of the order.
    Replace {
        price: Option<String>,
        qty: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow {
    pub root_cl_ord_id: String,
    /// The order's latest ClOrdID: OrigClOrdID (41) of the message.
    pub cl_ord_id: String,
    /// The latest order message, which the single-row builders read.
    pub entry_id: i64,
    pub symbol: String,
    pub old_price: String,
    pub old_qty: String,
    pub outcome: std::result::Result<Step, SkipReason>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkPlan {
    pub rows: Vec<PlanRow>,
}

impl BulkPlan {
    pub fn steps(&self) -> impl Iterator<Item = (&PlanRow, &Step)> {
        self.rows
            .iter()
            .filter_map(|row| row.outcome.as_ref().ok().map(|step| (row, step)))
    }
}

/// Plans `action` for each order in `orders` whose root ClOrdID is in `targets`, in blotter
/// order. `orders` must hold the current state of the orders the blotter shows.
pub fn plan(orders: &[BlotterOrder], targets: &BTreeSet<String>, action: &BulkAction) -> BulkPlan {
    let change = match action {
        BulkAction::Cancel => None,
        BulkAction::Replace(ticket) => Some(Change::parse(ticket)),
    };
    let mut seen = BTreeSet::new();
    let rows = orders
        .iter()
        .filter(|o| targets.contains(&o.root_cl_ord_id) && seen.insert(&o.root_cl_ord_id))
        .map(|order| PlanRow {
            root_cl_ord_id: order.root_cl_ord_id.clone(),
            cl_ord_id: order.latest_cl_ord_id.clone(),
            entry_id: order.latest_order_entry_id,
            symbol: order.symbol.clone(),
            old_price: order.price.clone(),
            old_qty: order.quantity.clone(),
            outcome: if !is_eligible(order) {
                Err(SkipReason::NotEligible)
            } else if let Some(change) = &change {
                change.step(order)
            } else {
                Ok(Step::Cancel {
                    multileg: order.multileg,
                })
            },
        })
        .collect();
    BulkPlan { rows }
}

/// A decimal with nine fraction digits, so tick and percent math is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Dec(i128);

impl Dec {
    const DIGITS: usize = 9;
    const ONE: i128 = 1_000_000_000;

    /// An optional sign and a decimal of [`super::decimal_parts`] with up to nine fraction
    /// digits.
    fn parse(text: &str) -> Option<Self> {
        let (negative, body) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let (whole, fraction) = super::decimal_parts(body)?;
        if body.len() > 24 || fraction.len() > Self::DIGITS {
            return None;
        }
        let mut value: i128 = if whole.is_empty() {
            0
        } else {
            whole.parse().ok()?
        };
        value = value.checked_mul(Self::ONE)?;
        let padded = format!("{fraction:0<9}");
        value += padded.parse::<i128>().ok()?;
        Some(Self(if negative { -value } else { value }))
    }

    fn format(self) -> String {
        let sign = if self.0 < 0 { "-" } else { "" };
        let abs = self.0.unsigned_abs();
        let one = Self::ONE.unsigned_abs();
        let fraction = format!("{:09}", abs % one);
        let fraction = fraction.trim_end_matches('0');
        if fraction.is_empty() {
            format!("{sign}{}", abs / one)
        } else {
            format!("{sign}{}.{fraction}", abs / one)
        }
    }

    fn add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    /// `self` changed by `percent` %.
    fn percent(self, percent: Self) -> Option<Self> {
        let hundred = 100 * Self::ONE;
        let factor = hundred.checked_add(percent.0)?;
        Some(Self(div_round(self.0.checked_mul(factor)?, hundred)))
    }

    /// Nearest multiple of `step`; halves round away from zero.
    fn round_to(self, step: Self) -> Option<Self> {
        div_round(self.0, step.0).checked_mul(step.0).map(Self)
    }

    fn is_whole(self) -> bool {
        self.0 % Self::ONE == 0
    }
}

/// `a / b` rounded to the nearest whole number, halves away from zero. `b` is positive.
fn div_round(a: i128, b: i128) -> i128 {
    let (quotient, remainder) = (a / b, a % b);
    if remainder.abs() * 2 >= b {
        quotient + a.signum()
    } else {
        quotient
    }
}

#[derive(Debug, Clone, Copy)]
enum PriceChange {
    Absolute(Dec),
    Amount(Dec),
    Ticks { count: Dec, tick: Dec },
    Percent { percent: Dec, tick: Dec },
}

#[derive(Debug, Clone, Copy)]
enum QtyChange {
    Absolute(Dec),
    Amount(Dec),
    Percent(Dec),
}

/// A parsed ticket, or `InvalidNumber` when a field does not parse. `None` keeps the value.
struct Change(std::result::Result<(Option<PriceChange>, Option<QtyChange>), SkipReason>);

impl Change {
    fn parse(ticket: &ReplaceTicket) -> Self {
        let number = |text: &str| Dec::parse(text.trim()).ok_or(SkipReason::InvalidNumber);
        let tick = || {
            number(&ticket.tick).and_then(|tick| {
                if tick.0 > 0 {
                    Ok(tick)
                } else {
                    Err(SkipReason::InvalidNumber)
                }
            })
        };
        let price = || -> std::result::Result<Option<PriceChange>, SkipReason> {
            if ticket.price.trim().is_empty() {
                return Ok(None);
            }
            let value = number(&ticket.price)?;
            Ok(Some(match ticket.price_mode {
                PriceMode::Absolute => PriceChange::Absolute(value),
                PriceMode::Amount => PriceChange::Amount(value),
                PriceMode::Ticks if value.is_whole() => PriceChange::Ticks {
                    count: value,
                    tick: tick()?,
                },
                PriceMode::Ticks => return Err(SkipReason::InvalidNumber),
                PriceMode::Percent => PriceChange::Percent {
                    percent: value,
                    tick: tick()?,
                },
            }))
        };
        let qty = || -> std::result::Result<Option<QtyChange>, SkipReason> {
            if ticket.qty.trim().is_empty() {
                return Ok(None);
            }
            let value = number(&ticket.qty)?;
            Ok(Some(match ticket.qty_mode {
                QtyMode::Absolute => QtyChange::Absolute(value),
                QtyMode::Amount => QtyChange::Amount(value),
                QtyMode::Percent => QtyChange::Percent(value),
            }))
        };
        Self(price().and_then(|price| Ok((price, qty()?))))
    }

    fn step(&self, order: &BlotterOrder) -> std::result::Result<Step, SkipReason> {
        if order.multileg {
            return Err(SkipReason::Multileg);
        }
        let (price_change, qty_change) = self.0?;
        let has_limit = matches!(order.order_type.as_str(), "2" | "4");
        let price_change = match price_change {
            Some(_) if !has_limit && qty_change.is_none() => return Err(SkipReason::NoLimitPrice),
            Some(change) if has_limit => Some(change),
            _ => None,
        };
        let old_new = |text: &str, apply: &dyn Fn(Dec) -> Option<Dec>| {
            let old = Dec::parse(text.trim()).ok_or(SkipReason::InvalidNumber)?;
            let new = apply(old).ok_or(SkipReason::InvalidNumber)?;
            Ok((old, new))
        };
        let price = price_change
            .map(|change| old_new(&order.price, &|old| change.apply(old)))
            .transpose()?;
        let qty = qty_change
            .map(|change| old_new(&order.quantity, &|old| change.apply(old)))
            .transpose()?;
        if price.is_some_and(|(_, new)| new.0 <= 0) {
            return Err(SkipReason::PriceNotPositive);
        }
        if let Some((_, new)) = qty {
            if new.0 <= 0 {
                return Err(SkipReason::QtyNotPositive);
            }
            let cum = Dec::parse(order.cum_qty.trim()).unwrap_or(Dec(0));
            if new <= cum {
                return Err(SkipReason::QtyNotAboveCumQty);
            }
        }
        let changed = |value: Option<(Dec, Dec)>| {
            value
                .filter(|(old, new)| old != new)
                .map(|(_, new)| new.format())
        };
        match (changed(price), changed(qty)) {
            (None, None) => Err(SkipReason::NoChange),
            (price, qty) => Ok(Step::Replace { price, qty }),
        }
    }
}

impl PriceChange {
    fn apply(self, old: Dec) -> Option<Dec> {
        match self {
            Self::Absolute(value) => Some(value),
            Self::Amount(value) => old.add(value),
            Self::Ticks { count, tick } => (count.0 / Dec::ONE)
                .checked_mul(tick.0)
                .and_then(|delta| old.add(Dec(delta)))
                .and_then(|new| new.round_to(tick)),
            Self::Percent { percent, tick } => {
                old.percent(percent).and_then(|new| new.round_to(tick))
            }
        }
    }
}

impl QtyChange {
    fn apply(self, old: Dec) -> Option<Dec> {
        match self {
            Self::Absolute(value) => Some(value),
            Self::Amount(value) => old.add(value),
            Self::Percent(percent) => old
                .percent(percent)
                .and_then(|new| new.round_to(Dec(Dec::ONE))),
        }
    }
}

/// Result of a bulk send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkReport {
    pub total: usize,
    pub sent: usize,
    pub skipped: Vec<(String, SkipReason)>,
    pub failed: Vec<(String, String)>,
}

impl BulkReport {
    /// "Sent k of n; skipped m (reason: count); count failed: reason". Skips and failures are
    /// grouped by reason, in first-seen order, so the notice stays short.
    pub fn notice(&self) -> String {
        fn grouped<T: PartialEq + Clone>(items: impl Iterator<Item = T>) -> Vec<(T, usize)> {
            let mut groups: Vec<(T, usize)> = Vec::new();
            for item in items {
                match groups.iter_mut().find(|(seen, _)| *seen == item) {
                    Some((_, count)) => *count += 1,
                    None => groups.push((item, 1)),
                }
            }
            groups
        }
        let mut text = format!(
            "Sent {} of {}; skipped {}",
            self.sent,
            self.total,
            self.skipped.len()
        );
        let skips = grouped(self.skipped.iter().map(|(_, reason)| *reason));
        if !skips.is_empty() {
            let skips: Vec<String> = skips
                .iter()
                .map(|(reason, count)| format!("{}: {count}", reason.label()))
                .collect();
            let _ = write!(text, " ({})", skips.join("; "));
        }
        for (error, count) in grouped(self.failed.iter().map(|(_, error)| error.as_str())) {
            let _ = write!(text, "; {count} failed: {error}");
        }
        text
    }
}

/// Sends each step of `plan` through `send` and counts the result.
pub fn execute(plan: &BulkPlan, mut send: impl FnMut(&PlanRow, &Step) -> Result<()>) -> BulkReport {
    let mut report = BulkReport {
        total: plan.rows.len(),
        ..BulkReport::default()
    };
    for row in &plan.rows {
        match &row.outcome {
            Err(reason) => report.skipped.push((row.cl_ord_id.clone(), *reason)),
            Ok(step) => match send(row, step) {
                Ok(()) => report.sent += 1,
                Err(error) => report
                    .failed
                    .push((row.cl_ord_id.clone(), error.to_string())),
            },
        }
    }
    report
}

/// The stored rows of a session and the orders it sent, from the unfiltered history, so a
/// timeline filter cannot hide a fill.
pub fn sent_orders(
    store: &Store,
    id: i64,
    dialect: impl Into<Dialect>,
) -> Result<(Vec<Entry>, Vec<BlotterOrder>)> {
    let rows = store.history(id, &Filter::default(), None)?;
    let orders = build_blotter(dialect, &rows)
        .into_iter()
        .filter(|order| !order.incoming)
        .collect();
    Ok((rows, orders))
}

/// The sessions with a bulk send in flight; web and desktop each hold one. A job needs a pass
/// from the gate, so a session runs at most one bulk send at a time.
#[derive(Debug, Clone, Default)]
pub struct BulkGate(Arc<Mutex<BTreeSet<i64>>>);

impl BulkGate {
    fn enter(&self, id: i64) -> Result<BulkPass> {
        let mut busy = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !busy.insert(id) {
            return Err(invalid(
                "A bulk action is still sending on this session. Wait for its result.",
            ));
        }
        Ok(BulkPass {
            gate: self.clone(),
            id,
        })
    }
}

/// Holds a session in the gate; dropping it, on any exit path, frees the session.
#[derive(Debug)]
struct BulkPass {
    gate: BulkGate,
    id: i64,
}

impl Drop for BulkPass {
    fn drop(&mut self) {
        let mut busy = self.gate.0.lock().unwrap_or_else(PoisonError::into_inner);
        busy.remove(&self.id);
    }
}

/// A bulk action planned at click time. It owns everything the send loop needs, so the loop
/// runs without the store, the session list, or any lock on them. It holds its session's pass
/// until it is dropped.
#[derive(Debug)]
pub struct BulkJob {
    dialect: Dialect,
    plan: BulkPlan,
    entries: Vec<Entry>,
    _pass: BulkPass,
}

impl BulkJob {
    /// Plans `action` on the current order state of session `id`; eligibility is checked now.
    /// Fails while another job of this session is alive.
    pub fn prepare(
        gate: &BulkGate,
        store: &Store,
        id: i64,
        dialect: impl Into<Dialect>,
        targets: &BTreeSet<String>,
        action: &BulkAction,
    ) -> Result<Self> {
        let dialect = dialect.into();
        let pass = gate.enter(id)?;
        let (rows, orders) = sent_orders(store, id, dialect)?;
        let plan = plan(&orders, targets, action);
        let entries = rows
            .into_iter()
            .filter(|entry| plan.rows.iter().any(|row| row.entry_id == entry.id))
            .collect();
        Ok(Self {
            dialect,
            plan,
            entries,
            _pass: pass,
        })
    }

    /// The number of messages the job sends.
    pub fn steps(&self) -> usize {
        self.plan.steps().count()
    }

    /// Builds and sends each step through `send`, in plan order.
    pub fn run(&self, mut send: impl FnMut(Send) -> Result<()>) -> BulkReport {
        execute(&self.plan, |row, step| {
            let entry = self
                .entries
                .iter()
                .find(|entry| entry.id == row.entry_id)
                .ok_or_else(|| invalid("The order message is no longer stored."))?;
            send(message(self.dialect, entry, step, now())?)
        })
    }
}

/// Sends one message and waits until the session has run it. A session holds one command at
/// a time, so the next message of a bulk action can only go after this one.
pub fn send_and_wait(session: &Handle, message: Send) -> Result<()> {
    session.send_confirmed(message, Duration::from_secs(4))
}

/// Builds the message of `step` from the order's latest order message, with the same
/// builders as the single-row Cancel and Replace.
pub fn message(
    dialect: impl Into<Dialect>,
    entry: &Entry,
    step: &Step,
    time: UtcMillis,
) -> Result<Send> {
    let dialect = dialect.into();
    dialect.require_standard_orders()?;
    let version = dialect.version();
    let mut decoder = dialect.decoder();
    let msg = decoder
        .decode(&entry.raw)
        .map_err(|_| invalid("Cannot decode selected order message."))?;
    match step {
        Step::Cancel { multileg: true } => {
            let ticket = MultilegTicket::from_sent(MultilegAction::Cancel, version, msg)?;
            let app =
                ticket.application_with_additional(version, fresh_multileg_id(time), time, "")?;
            Ok(Send::Tags(app))
        }
        Step::Cancel { multileg: false } => {
            let order = Order::from_sent(OrderKind::Cancel, version, msg)?;
            order.validate()?;
            Ok(Send::Order(order))
        }
        Step::Replace { price, qty } => {
            let mut order = Order::from_sent(OrderKind::Replace, version, msg)?;
            if let Some(price) = price {
                price.clone_into(&mut order.values.price);
            }
            if let Some(qty) = qty {
                qty.clone_into(&mut order.values.quantity);
            }
            order.validate()?;
            Ok(Send::Order(order))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::too_many_lines)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn order(
        root: &str,
        status: &str,
        kind: &str,
        price: &str,
        qty: &str,
        cum: &str,
    ) -> BlotterOrder {
        BlotterOrder {
            root_cl_ord_id: root.into(),
            latest_cl_ord_id: format!("{root}-latest"),
            latest_order_entry_id: 1,
            working_order_entry_id: 1,
            latest_replace_entry_id: None,
            latest_cancel_entry_id: None,
            latest_trade_entry_id: None,
            pending_incoming_kind: None,
            latest_entry_id: 1,
            symbol: "X".into(),
            customer: String::new(),
            side: "1".into(),
            order_type: kind.into(),
            quantity: qty.into(),
            price: price.into(),
            cum_qty: cum.into(),
            leaves_qty: String::new(),
            unreported: crate::status::Unreported::Sent,
            incoming: false,
            multileg: false,
            mleg_asset: None,
            chain_entry_ids: Vec::new(),
            order_id: String::new(),
            orig_cl_ord_id: String::new(),
            account: String::new(),
            tif: String::new(),
            ord_status: status.into(),
            exec_type: String::new(),
            avg_px: String::new(),
            last_px: String::new(),
            text: String::new(),
            first_time: UtcMillis(0),
            last_time: UtcMillis(0),
            pending_request: None,
        }
    }

    fn limit(root: &str) -> BlotterOrder {
        order(root, "0", "2", "10.00", "100", "0")
    }

    fn all(orders: &[BlotterOrder]) -> BTreeSet<String> {
        orders.iter().map(|o| o.root_cl_ord_id.clone()).collect()
    }

    fn ticket(price_mode: PriceMode, price: &str, qty_mode: QtyMode, qty: &str) -> BulkAction {
        BulkAction::Replace(ReplaceTicket {
            price_mode,
            price: price.into(),
            qty_mode,
            qty: qty.into(),
            ..ReplaceTicket::default()
        })
    }

    fn one(order: BlotterOrder, action: &BulkAction) -> std::result::Result<Step, SkipReason> {
        let orders = [order];
        let mut rows = plan(&orders, &all(&orders), action).rows;
        assert_eq!(rows.len(), 1);
        rows.remove(0).outcome
    }

    #[allow(clippy::unnecessary_wraps, reason = "compared with a plan outcome")]
    fn replace(price: Option<&str>, qty: Option<&str>) -> std::result::Result<Step, SkipReason> {
        Ok(Step::Replace {
            price: price.map(Into::into),
            qty: qty.map(Into::into),
        })
    }

    #[test]
    fn eligibility_excludes_done_and_pending_orders() {
        for status in ["2", "3", "4", "8", "C", "6", "E"] {
            assert!(
                !is_eligible(&order("A", status, "2", "1", "1", "0")),
                "{status}"
            );
        }
        for status in ["", "0", "1", "5", "A"] {
            assert!(
                is_eligible(&order("A", status, "2", "1", "1", "0")),
                "{status}"
            );
        }
        let mut waiting = limit("A");
        waiting.pending_request = Some("C9".into());
        assert!(!is_eligible(&waiting));
    }

    #[test]
    fn cancel_plans_one_cancel_per_eligible_target_in_scope() {
        let mut mleg = limit("M");
        mleg.multileg = true;
        let orders = [
            limit("A"),
            order("F", "2", "2", "10", "100", "100"),
            mleg,
            limit("B"),
        ];
        let targets: BTreeSet<String> = ["A", "F", "M", "OTHER"].map(String::from).into();
        let plan = plan(&orders, &targets, &BulkAction::Cancel);
        let rows: Vec<_> = plan
            .rows
            .iter()
            .map(|r| {
                (
                    r.root_cl_ord_id.as_str(),
                    r.cl_ord_id.as_str(),
                    r.outcome.clone(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("A", "A-latest", Ok(Step::Cancel { multileg: false })),
                ("F", "F-latest", Err(SkipReason::NotEligible)),
                ("M", "M-latest", Ok(Step::Cancel { multileg: true })),
            ]
        );
        assert_eq!(eligible_count(&orders, &targets), 2);
        assert_eq!(eligible_count(&orders, &all(&orders)), 3);
    }

    #[test]
    fn each_skip_reason() {
        use PriceMode as P;
        use QtyMode as Q;
        let filled = order("A", "2", "2", "10", "100", "100");
        let mut mleg = limit("A");
        mleg.multileg = true;
        let market = order("A", "0", "1", "MKT", "100", "0");
        let stop = order("A", "0", "3", "", "100", "0");
        let partial = order("A", "1", "2", "10.00", "100", "40");
        let price_up = ticket(P::Amount, "1", Q::Absolute, "");
        let cases = [
            (filled, price_up.clone(), SkipReason::NotEligible),
            (mleg, price_up.clone(), SkipReason::Multileg),
            (market.clone(), price_up.clone(), SkipReason::NoLimitPrice),
            (stop, price_up, SkipReason::NoLimitPrice),
            (
                limit("A"),
                ticket(P::Absolute, "0", Q::Absolute, ""),
                SkipReason::PriceNotPositive,
            ),
            (
                limit("A"),
                ticket(P::Amount, "-10", Q::Absolute, ""),
                SkipReason::PriceNotPositive,
            ),
            (
                limit("A"),
                ticket(P::Percent, "-100", Q::Absolute, ""),
                SkipReason::PriceNotPositive,
            ),
            (
                limit("A"),
                ticket(P::Absolute, "", Q::Absolute, "0"),
                SkipReason::QtyNotPositive,
            ),
            (
                limit("A"),
                ticket(P::Absolute, "", Q::Amount, "-100"),
                SkipReason::QtyNotPositive,
            ),
            (
                partial.clone(),
                ticket(P::Absolute, "", Q::Absolute, "40"),
                SkipReason::QtyNotAboveCumQty,
            ),
            (
                partial,
                ticket(P::Absolute, "", Q::Percent, "-60"),
                SkipReason::QtyNotAboveCumQty,
            ),
            (
                limit("A"),
                ticket(P::Absolute, "", Q::Absolute, ""),
                SkipReason::NoChange,
            ),
            (
                limit("A"),
                ticket(P::Absolute, "10", Q::Absolute, "100.0"),
                SkipReason::NoChange,
            ),
            (
                limit("A"),
                ticket(P::Percent, "0.04", Q::Absolute, ""),
                SkipReason::NoChange,
            ),
            (
                limit("A"),
                ticket(P::Absolute, "abc", Q::Absolute, ""),
                SkipReason::InvalidNumber,
            ),
            (
                limit("A"),
                ticket(P::Ticks, "1.5", Q::Absolute, ""),
                SkipReason::InvalidNumber,
            ),
            (
                limit("A"),
                ticket(P::Amount, "1", Q::Absolute, "1e3"),
                SkipReason::InvalidNumber,
            ),
            (
                order("A", "0", "2", "oops", "100", "0"),
                ticket(P::Amount, "1", Q::Absolute, ""),
                SkipReason::InvalidNumber,
            ),
            (
                market,
                ticket(P::Absolute, "", Q::Percent, "x"),
                SkipReason::InvalidNumber,
            ),
        ];
        for (order, action, reason) in cases {
            assert_eq!(one(order, &action), Err(reason), "{action:?}");
        }
        for tick in ["0", "-0.01", "", "x"] {
            let action = BulkAction::Replace(ReplaceTicket {
                price_mode: PriceMode::Ticks,
                price: "2".into(),
                tick: tick.into(),
                ..ReplaceTicket::default()
            });
            assert_eq!(
                one(limit("A"), &action),
                Err(SkipReason::InvalidNumber),
                "{tick:?}"
            );
        }
    }

    #[test]
    fn price_and_qty_math_and_rounding() {
        use PriceMode as P;
        use QtyMode as Q;
        let at = |price: &str| order("A", "0", "2", price, "100", "0");
        let tick = |price_mode, price: &str, tick: &str| {
            BulkAction::Replace(ReplaceTicket {
                price_mode,
                price: price.into(),
                tick: tick.into(),
                ..ReplaceTicket::default()
            })
        };
        let cases = vec![
            (
                at("10.00"),
                ticket(P::Ticks, "2", Q::Absolute, ""),
                replace(Some("10.02"), None),
            ),
            (
                at("10.00"),
                ticket(P::Ticks, "+2", Q::Absolute, ""),
                replace(Some("10.02"), None),
            ),
            (
                at("10.00"),
                ticket(P::Ticks, "-3", Q::Absolute, ""),
                replace(Some("9.97"), None),
            ),
            (
                at("10.003"),
                ticket(P::Ticks, "1", Q::Absolute, ""),
                replace(Some("10.01"), None),
            ),
            (
                at("10.00"),
                ticket(P::Percent, "1.5", Q::Absolute, ""),
                replace(Some("10.15"), None),
            ),
            (
                at("9.99"),
                ticket(P::Percent, "10", Q::Absolute, ""),
                replace(Some("10.99"), None),
            ),
            (
                at("10.05"),
                ticket(P::Percent, "-10", Q::Absolute, ""),
                replace(Some("9.05"), None),
            ),
            (
                at("10.00"),
                tick(P::Percent, "3", "0.05"),
                replace(Some("10.3"), None),
            ),
            (
                at("10.01"),
                tick(P::Percent, "1", "0.05"),
                replace(Some("10.1"), None),
            ),
            (
                at("100"),
                tick(P::Ticks, "1", "0.25"),
                replace(Some("100.25"), None),
            ),
            (
                at("10.00"),
                ticket(P::Amount, "0.005", Q::Absolute, ""),
                replace(Some("10.005"), None),
            ),
            (
                at("10.00"),
                ticket(P::Amount, "-0.5", Q::Absolute, ""),
                replace(Some("9.5"), None),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "10.007", Q::Absolute, ""),
                replace(Some("10.007"), None),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "+11", Q::Absolute, ""),
                replace(Some("11"), None),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "", Q::Absolute, "250"),
                replace(None, Some("250")),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "", Q::Amount, "5"),
                replace(None, Some("105")),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "", Q::Amount, "0.5"),
                replace(None, Some("100.5")),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "", Q::Percent, "12.5"),
                replace(None, Some("113")),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "", Q::Percent, "-33"),
                replace(None, Some("67")),
            ),
            (
                at("10.00"),
                ticket(P::Absolute, "10", Q::Amount, "1"),
                replace(None, Some("101")),
            ),
            (
                at("10.00"),
                ticket(P::Amount, "1", Q::Amount, "1"),
                replace(Some("11"), Some("101")),
            ),
            (
                order("A", "0", "1", "MKT", "100", "0"),
                ticket(P::Amount, "1", Q::Amount, "1"),
                replace(None, Some("101")),
            ),
        ];
        for (order, action, expected) in cases {
            assert_eq!(one(order, &action), expected, "{action:?}");
        }
    }

    #[test]
    fn report_counts_and_names_skips_and_failures() {
        let orders = [
            limit("A"),
            order("F", "2", "2", "10", "100", "100"),
            limit("B"),
        ];
        let plan = plan(&orders, &all(&orders), &BulkAction::Cancel);
        let report = execute(&plan, |row, _| {
            if row.root_cl_ord_id == "B" {
                Err(invalid("link down"))
            } else {
                Ok(())
            }
        });
        assert_eq!((report.total, report.sent), (3, 1));
        assert_eq!(
            report.notice(),
            "Sent 1 of 3; skipped 1 (not eligible: 1); 1 failed: link down"
        );
    }

    /// The notice stays short: failures and skips are grouped by reason with a count.
    #[test]
    fn notice_groups_failures_and_skips_by_reason_with_a_count() {
        let mut report = BulkReport {
            total: 150,
            sent: 31,
            ..BulkReport::default()
        };
        for n in 0..119 {
            report
                .failed
                .push((format!("C{n}"), "session is not active".into()));
        }
        assert_eq!(
            report.notice(),
            "Sent 31 of 150; skipped 0; 119 failed: session is not active"
        );
        report.failed.truncate(2);
        report.failed.push(("X".into(), "link down".into()));
        report.skipped = vec![
            ("S1".into(), SkipReason::NotEligible),
            ("S2".into(), SkipReason::NotEligible),
            ("S3".into(), SkipReason::InvalidNumber),
        ];
        let notice = report.notice();
        assert!(
            notice.starts_with("Sent 31 of 150; skipped 3 ("),
            "{notice}"
        );
        assert!(notice.contains("not eligible: 2"), "{notice}");
        assert!(
            notice.ends_with("; 2 failed: session is not active; 1 failed: link down"),
            "{notice}"
        );
        assert!(!notice.contains("S1") && !notice.contains("C0"), "{notice}");
    }

    /// Bulk Replace reads the same decimal form as the ticket.
    #[test]
    fn bulk_numbers_accept_a_missing_whole_or_fraction_and_reject_exponents_and_commas() {
        for (text, value) in [
            (".5", 500_000_000),
            ("5.", 5_000_000_000),
            ("-.25", -250_000_000),
        ] {
            assert_eq!(Dec::parse(text), Some(Dec(value)), "{text:?}");
        }
        for bad in ["", ".", "-", "1e1", "1,5", "1.2.3", "1 5"] {
            assert_eq!(Dec::parse(bad), None, "{bad:?}");
        }
    }

    fn decimal() -> impl Strategy<Value = String> {
        prop_oneof![
            (0u32..100_000, 0u32..4).prop_map(|(units, scale)| {
                let text = units.to_string();
                let scale = scale as usize;
                if scale == 0 || text.len() <= scale {
                    text
                } else {
                    format!(
                        "{}.{}",
                        &text[..text.len() - scale],
                        &text[text.len() - scale..]
                    )
                }
            }),
            Just(String::new()),
        ]
    }

    fn signed() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => (prop::sample::select(vec!["", "+", "-"]), decimal()).prop_map(|(s, d)| format!("{s}{d}")),
            1 => prop::sample::select(vec!["abc", "1e3", "--1", ".", "1.2.3", " 7 "]).prop_map(String::from),
        ]
    }

    fn any_order() -> impl Strategy<Value = BlotterOrder> {
        (
            0u8..40,
            prop::sample::select(vec![
                "", "0", "1", "2", "3", "4", "5", "6", "8", "A", "C", "E",
            ]),
            prop::sample::select(vec!["1", "2", "3", "4"]),
            decimal(),
            1u32..1000,
            0u32..1000,
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(root, status, kind, price, qty, cum, multileg, waiting)| {
                let price = if kind == "1" { "MKT".to_owned() } else { price };
                let mut o = order(
                    &format!("R{root}"),
                    status,
                    kind,
                    &price,
                    &qty.to_string(),
                    &(cum % (qty + 1)).to_string(),
                );
                o.multileg = multileg;
                o.pending_request = waiting.then(|| "PENDING".into());
                o
            })
    }

    fn any_action() -> impl Strategy<Value = BulkAction> {
        let ticket = (
            prop::sample::select(PriceMode::ALL.to_vec()),
            signed(),
            prop::sample::select(QtyMode::ALL.to_vec()),
            signed(),
            prop::sample::select(vec!["0.01", "0.05", "0.25", "1", "0", "x"]),
        )
            .prop_map(|(price_mode, price, qty_mode, qty, tick)| {
                BulkAction::Replace(ReplaceTicket {
                    price_mode,
                    price,
                    qty_mode,
                    qty,
                    tick: tick.into(),
                })
            });
        prop_oneof![1 => Just(BulkAction::Cancel), 4 => ticket]
    }

    fn number(text: &str) -> f64 {
        text.parse().unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        /// I1, I2, I3, I4, I5 for random orders, tickets, and targets.
        #[test]
        fn plan_never_breaks_the_bulk_invariants(
            orders in prop::collection::vec(any_order(), 0..12),
            picks in prop::collection::vec(0u8..48, 0..16),
            action in any_action(),
        ) {
            let mut seen = BTreeSet::new();
            let orders: Vec<_> = orders
                .into_iter()
                .filter(|o| seen.insert(o.root_cl_ord_id.clone()))
                .collect();
            let targets: BTreeSet<String> = picks.iter().map(|p| format!("R{p}")).collect();
            let plan = plan(&orders, &targets, &action);
            let in_scope: Vec<_> = orders
                .iter()
                .filter(|o| targets.contains(&o.root_cl_ord_id))
                .collect();
            // I5 and I2: one row for each shown and targeted order, no other row.
            prop_assert_eq!(plan.rows.len(), in_scope.len());
            for (row, order) in plan.rows.iter().zip(&in_scope) {
                prop_assert_eq!(&row.root_cl_ord_id, &order.root_cl_ord_id);
                prop_assert_eq!(&row.cl_ord_id, &order.latest_cl_ord_id);
                prop_assert_eq!(row.entry_id, order.latest_order_entry_id);
                let Ok(step) = &row.outcome else { continue };
                // I1: only eligible orders get a message.
                prop_assert!(is_eligible(order));
                match (step, &action) {
                    (Step::Cancel { multileg }, BulkAction::Cancel) => {
                        prop_assert_eq!(*multileg, order.multileg);
                    }
                    (Step::Replace { price, qty }, BulkAction::Replace(ticket)) => {
                        prop_assert!(!order.multileg);
                        prop_assert!(price.is_some() || qty.is_some());
                        // I4: an empty field never changes its value.
                        if ticket.price.trim().is_empty() {
                            prop_assert!(price.is_none());
                        }
                        if ticket.qty.trim().is_empty() {
                            prop_assert!(qty.is_none());
                        }
                        // I3: no price <= 0, no qty <= 0 or <= CumQty.
                        if let Some(price) = price {
                            prop_assert!(matches!(order.order_type.as_str(), "2" | "4"));
                            prop_assert!(number(price) > 0.0);
                            prop_assert!(price.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
                        }
                        if let Some(qty) = qty {
                            prop_assert!(number(qty) > 0.0);
                            prop_assert!(number(qty) > number(&order.cum_qty));
                            prop_assert!(qty.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
                        }
                    }
                    _ => prop_assert!(false, "step does not match the action"),
                }
            }
            if action == BulkAction::Cancel {
                prop_assert_eq!(plan.steps().count(), eligible_count(&orders, &targets));
            }
        }
    }
}
