use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::context::{Context, OrderContext, Source, read_order};
use super::{Action, Report};
use crate::Result;
use crate::dialect::Dialect;
use crate::store::{Direction, Entry};
use fix_dict::Version;

pub(crate) const DEC_SCALE: u128 = 1_000_000;
const DEC_SCALE_I128: i128 = 1_000_000;
const MAX_SYMBOL_PRICES: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionActionDefaults {
    #[serde(default)]
    pub last_qty: String,
    #[serde(default)]
    pub last_px: String,
    #[serde(default)]
    pub ord_rej_reason: String,
    #[serde(default)]
    pub cxl_rej_reason: String,
    #[serde(default)]
    pub exec_restatement_reason: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub additional: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionDefaults {
    #[serde(default)]
    pub actions: BTreeMap<String, ExecutionActionDefaults>,
    #[serde(default)]
    pub symbol_prices: BTreeMap<String, String>,
    #[serde(default)]
    pub last_price: String,
}

impl ExecutionDefaults {
    pub fn for_action(&self, action: Action) -> ExecutionActionDefaults {
        self.actions.get(action.key()).cloned().unwrap_or_default()
    }

    pub fn symbol_price(&self, symbol: &str) -> Option<&str> {
        let key = symbol.trim();
        if key.is_empty() {
            return None;
        }
        self.symbol_prices
            .get(key)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Saves user preferences after sending an execution report.
    pub fn record_sent(&mut self, report: &Report, additional: &str, symbol: &str) {
        self.record_inner(report, additional, symbol, None);
    }

    /// Saves only fields the user explicitly edited before closing a dialog.
    /// Returns `true` if any persisted preference changed.
    pub fn record_edits(
        &mut self,
        report: &Report,
        additional: &str,
        symbol: &str,
        edited_tags: &BTreeSet<u32>,
        additional_edited: bool,
    ) -> bool {
        if edited_tags.is_empty() && !additional_edited {
            return false;
        }
        let before = self.clone();
        self.record_inner(
            report,
            additional,
            symbol,
            Some((edited_tags, additional_edited)),
        );
        *self != before
    }

    fn record_inner(
        &mut self,
        report: &Report,
        additional: &str,
        symbol: &str,
        filter: Option<(&BTreeSet<u32>, bool)>,
    ) {
        let tag_allowed = |tag: u32| filter.is_none_or(|(tags, _)| tags.contains(&tag));
        let add_allowed = filter.is_none_or(|(_, add)| add);
        let action = report.action;
        let entry = self.actions.entry(action.key().to_owned()).or_default();

        if action == Action::PartialFill && tag_allowed(32) {
            let qty = report.value(32).trim();
            if !qty.is_empty() && parse_qty(qty).is_some_and(|v| v > 0) {
                qty.clone_into(&mut entry.last_qty);
            }
        }
        if action.has_trade_values() && tag_allowed(31) {
            let px = report.value(31).trim();
            if !px.is_empty() && parse_signed_decimal(px).is_some() {
                px.clone_into(&mut entry.last_px);
                px.clone_into(&mut self.last_price);
                let sym = symbol.trim();
                if !sym.is_empty() {
                    if !self.symbol_prices.contains_key(sym)
                        && self.symbol_prices.len() >= MAX_SYMBOL_PRICES
                        && let Some(oldest) = self.symbol_prices.keys().next().cloned()
                    {
                        self.symbol_prices.remove(&oldest);
                    }
                    self.symbol_prices.insert(sym.to_owned(), px.to_owned());
                }
            }
        }
        if report.has_field(103) && tag_allowed(103) {
            report
                .value(103)
                .trim()
                .clone_into(&mut entry.ord_rej_reason);
        }
        if report.has_field(102) && tag_allowed(102) {
            report
                .value(102)
                .trim()
                .clone_into(&mut entry.cxl_rej_reason);
        }
        if report.has_field(378) && tag_allowed(378) {
            report
                .value(378)
                .trim()
                .clone_into(&mut entry.exec_restatement_reason);
        }
        if report.has_field(58) && tag_allowed(58) {
            report.value(58).trim().clone_into(&mut entry.text);
        }
        if add_allowed {
            additional.trim().clone_into(&mut entry.additional);
        }
    }
}

/// Base quantities and notional from prior executions on this order chain, used
/// both for initial population and live recalculation as the user edits fields.
#[derive(Debug, Clone, Default)]
pub struct OrderCalculationBase {
    pub prior_cum: u128,
    pub prior_notional: i128,
    pub prior_avg_px: Option<String>,
    pub order_qty: Option<u128>,
    pub has_prior_fills: bool,
}

#[derive(Debug, Clone)]
pub struct PopulatedReport {
    pub report: Report,
    pub calc_base: OrderCalculationBase,
    pub additional: String,
    pub symbol: String,
    pub summary_hint: Option<String>,
}

#[derive(Debug, Clone)]
struct TrackedTrade {
    exec_id: String,
    qty: u128,
    px: i128,
    raw_qty: String,
    raw_px: String,
    active: bool,
}

#[derive(Debug, Default)]
struct OrderChainState {
    origin_entry_id: Option<i64>,
    assigned_order_id: Option<String>,
    working_terms: Option<OrderContext>,
    terms_before_row: Option<OrderContext>,
    trades: Vec<TrackedTrade>,
    clicked_trade: Option<TrackedTrade>,
    last_sent_cum: Option<String>,
    last_sent_avg: Option<String>,
    last_sent_status: Option<String>,
    last_sent_qty: Option<String>,
}

impl OrderChainState {
    fn from_history(context: &Context, child: Option<usize>, entries: &[Entry]) -> Self {
        let Ok(target) = context.order(child) else {
            return Self::default();
        };
        let mut sorted: Vec<&Entry> = entries
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "D" | "AB" | "E" | "G" | "AC" | "F" | "H" | "8" | "9"
                )
            })
            .collect();
        sorted.sort_by_key(|e| e.id);

        let decoded = decode_chain_candidates(context.dialect, &sorted);
        let (cl_ids, order_ids) = collect_connected_ids(target, &decoded);

        let rejected_requests: BTreeSet<String> = decoded
            .iter()
            .filter(|item| {
                item.matches(&cl_ids, &order_ids)
                    && item.direction == Direction::Sent
                    && item.status == "Sent"
                    && item.kind == "9"
                    && !item.cl_ord_id.is_empty()
            })
            .map(|item| item.cl_ord_id.clone())
            .collect();

        let mut state = Self::default();
        for item in &decoded {
            if !item.matches(&cl_ids, &order_ids) {
                continue;
            }
            state.apply_entry(context.version, context.row(), item, &rejected_requests);
        }
        state
    }

    fn apply_entry(
        &mut self,
        version: Version,
        clicked_row: i64,
        item: &DecodedEntry,
        rejected_requests: &BTreeSet<String>,
    ) {
        let is_sent = item.direction == Direction::Sent && item.status == "Sent";
        let is_received = item.direction == Direction::Received
            && (item.status == "Received" || item.status.starts_with(super::automation::SKIPPED));

        if item.id == clicked_row && self.terms_before_row.is_none() {
            self.terms_before_row = self.working_terms.clone();
        }

        if is_received && matches!(item.kind.as_str(), "D" | "AB" | "E") {
            if self.origin_entry_id.is_none() {
                self.origin_entry_id = Some(item.id);
            }
            if let Some(order) = &item.order {
                self.working_terms = Some(order.clone());
            }
        } else if is_received && matches!(item.kind.as_str(), "G" | "AC") {
            if item.id < clicked_row
                && !rejected_requests.contains(&item.cl_ord_id)
                && let Some(order) = &item.order
            {
                merge_terms(&mut self.working_terms, order);
            }
        } else if is_sent && matches!(item.kind.as_str(), "8" | "9") {
            if !item.order_id.is_empty() {
                self.assigned_order_id = Some(item.order_id.clone());
            }
            if item.kind == "8" {
                self.apply_sent_execution(version, clicked_row, item);
            }
        }
    }

    fn apply_sent_execution(&mut self, version: Version, clicked_row: i64, item: &DecodedEntry) {
        let Some(order) = &item.order else {
            return;
        };
        let exec_type = order.value(150);
        let trans_type = order.value(20);
        let exec_id = order.value(17);
        let exec_ref = order.value(19);
        let raw_qty = order.value(32);
        let raw_px = order.value(31);

        let is_bust = if version == Version::Fix42 {
            trans_type == "1"
        } else {
            exec_type == "H"
        };
        let is_correct = if version == Version::Fix42 {
            trans_type == "2"
        } else {
            exec_type == "G"
        };
        let is_fill = if version == Version::Fix42 {
            matches!(exec_type, "1" | "2") && trans_type == "0"
        } else {
            exec_type == "F"
        };

        if is_bust {
            deactivate_trade(&mut self.trades, exec_ref);
        } else if is_correct {
            deactivate_trade(&mut self.trades, exec_ref);
            if let Some(trade) = build_trade(exec_id, raw_qty, raw_px) {
                if item.id == clicked_row {
                    self.clicked_trade = Some(trade.clone());
                }
                self.trades.push(trade);
            }
        } else if is_fill && let Some(trade) = build_trade(exec_id, raw_qty, raw_px) {
            if item.id == clicked_row {
                self.clicked_trade = Some(trade.clone());
            }
            self.trades.push(trade);
        }

        if exec_type == "5" {
            merge_terms(&mut self.working_terms, order);
        } else if self.working_terms.is_none() {
            self.working_terms = Some(order.clone());
        }
        if !order.value(14).is_empty() {
            self.last_sent_cum = Some(order.value(14).to_owned());
        }
        if !order.value(6).is_empty() {
            self.last_sent_avg = Some(order.value(6).to_owned());
        }
        if !order.value(39).is_empty() {
            self.last_sent_status = Some(order.value(39).to_owned());
        }
        if !order.value(38).is_empty() {
            self.last_sent_qty = Some(order.value(38).to_owned());
        }
    }

    fn prior_totals(&self) -> (u128, i128) {
        let mut trade_cum: u128 = 0;
        let mut trade_notional: i128 = 0;
        let mut notional_ok = true;
        for trade in self.trades.iter().filter(|t| t.active) {
            trade_cum = trade_cum.saturating_add(trade.qty);
            if let Some(prod) = i128::try_from(trade.qty)
                .ok()
                .and_then(|q| q.checked_mul(trade.px))
                .and_then(|p| trade_notional.checked_add(p))
            {
                trade_notional = prod;
            } else {
                notional_ok = false;
            }
        }
        if let Some(sent_cum) = self.last_sent_cum.as_deref().and_then(parse_qty) {
            if sent_cum == trade_cum && notional_ok {
                return (trade_cum, trade_notional);
            }
            let notional = self
                .last_sent_avg
                .as_deref()
                .and_then(parse_signed_decimal)
                .and_then(|avg| i128::try_from(sent_cum).ok()?.checked_mul(avg))
                .unwrap_or(0);
            return (sent_cum, notional);
        }
        (trade_cum, if notional_ok { trade_notional } else { 0 })
    }

    fn prior_avg_str(&self, prior_cum: u128, prior_notional: i128) -> String {
        if prior_cum == 0 {
            return "0".into();
        }
        if let Some(avg) = weighted_avg_px(prior_notional, prior_cum) {
            return format_signed_decimal(avg);
        }
        self.last_sent_avg
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".into())
    }

    fn last_trade_px(&self) -> Option<&str> {
        self.trades
            .iter()
            .rev()
            .find(|t| t.active && !t.raw_px.is_empty())
            .map(|t| t.raw_px.as_str())
    }

    fn target_trade(&self) -> Option<&TrackedTrade> {
        self.clicked_trade
            .as_ref()
            .or_else(|| self.trades.iter().rev().find(|t| t.active))
    }

    fn current_status(&self, order_qty: Option<u128>, prior_cum: u128) -> &'static str {
        if let Some(status) = self.last_sent_status.as_deref() {
            return match status {
                "0" => "0",
                "1" => "1",
                "2" => "2",
                "3" => "3",
                "4" => "4",
                "5" => "5",
                "6" => "6",
                "7" => "7",
                "8" => "8",
                "9" => "9",
                "A" => "A",
                "B" => "B",
                "C" => "C",
                "E" => "E",
                _ => derived_status(order_qty, prior_cum),
            };
        }
        derived_status(order_qty, prior_cum)
    }

    fn fallback_order_id(&self, context: &Context, child: Option<usize>) -> String {
        if let Some(id) = &self.assigned_order_id {
            return id.clone();
        }
        if let Some(origin) = self.origin_entry_id {
            return if let Some(index) = child {
                format!("FT-R{origin}-{}", index + 1)
            } else {
                format!("FT-R{origin}")
            };
        }
        context.order_id(child)
    }
}

#[derive(Debug)]
struct DecodedEntry {
    id: i64,
    direction: Direction,
    status: String,
    kind: String,
    cl_ord_id: String,
    orig_cl_ord_id: String,
    order_id: String,
    order: Option<OrderContext>,
}

impl DecodedEntry {
    fn matches(&self, cl_ids: &BTreeSet<String>, order_ids: &BTreeSet<String>) -> bool {
        (!self.cl_ord_id.is_empty() && cl_ids.contains(&self.cl_ord_id))
            || (!self.orig_cl_ord_id.is_empty() && cl_ids.contains(&self.orig_cl_ord_id))
            || (!self.order_id.is_empty() && order_ids.contains(&self.order_id))
    }
}

fn decode_chain_candidates(dialect: Dialect, entries: &[&Entry]) -> Vec<DecodedEntry> {
    let version = dialect.version();
    let dict = version.dictionary();
    let Some(report_def) = dict.message("8") else {
        return Vec::new();
    };
    let mut decoder = dialect.decoder();
    let mut out = Vec::new();

    for entry in entries {
        let Ok(msg) = decoder.decode(&entry.raw) else {
            continue;
        };
        if msg.begin_string() != dict.begin_string.as_bytes() {
            continue;
        }
        let Some(def) = dict.message(&entry.kind) else {
            continue;
        };
        if entry.kind == "E" {
            if let Ok(ctx) = Context::read(dialect, entry) {
                for (index, _) in ctx.children() {
                    if let Ok(child_order) = ctx.order(Some(index)) {
                        out.push(DecodedEntry {
                            id: entry.id,
                            direction: entry.direction,
                            status: entry.status.clone(),
                            kind: entry.kind.clone(),
                            cl_ord_id: child_order.value(11).to_owned(),
                            orig_cl_ord_id: child_order.value(41).to_owned(),
                            order_id: child_order.value(37).to_owned(),
                            order: Some(child_order.clone()),
                        });
                    }
                }
            }
            continue;
        }
        let fields = msg.fields();
        let order = read_order(version, fields, &def.body, &report_def.body).ok();
        let str_val = |tag| {
            fields
                .get(tag)
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .unwrap_or_default()
                .to_owned()
        };
        out.push(DecodedEntry {
            id: entry.id,
            direction: entry.direction,
            status: entry.status.clone(),
            kind: entry.kind.clone(),
            cl_ord_id: str_val(11),
            orig_cl_ord_id: str_val(41),
            order_id: str_val(37),
            order,
        });
    }
    out
}

fn collect_connected_ids(
    target: &OrderContext,
    decoded: &[DecodedEntry],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut cl_ids = BTreeSet::new();
    let mut order_ids = BTreeSet::new();
    for val in [target.value(11), target.value(41)] {
        if !val.is_empty() {
            cl_ids.insert(val.to_owned());
        }
    }
    if !target.value(37).is_empty() {
        order_ids.insert(target.value(37).to_owned());
    }
    loop {
        let mut grew = false;
        for item in decoded {
            if !item.matches(&cl_ids, &order_ids) {
                continue;
            }
            if !item.cl_ord_id.is_empty() && cl_ids.insert(item.cl_ord_id.clone()) {
                grew = true;
            }
            if !item.orig_cl_ord_id.is_empty() && cl_ids.insert(item.orig_cl_ord_id.clone()) {
                grew = true;
            }
            if !item.order_id.is_empty() && order_ids.insert(item.order_id.clone()) {
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    (cl_ids, order_ids)
}

fn merge_terms(slot: &mut Option<OrderContext>, incoming: &OrderContext) {
    let Some(existing) = slot.as_mut() else {
        *slot = Some(incoming.clone());
        return;
    };
    for (tag, val) in &incoming.fields {
        if val.is_empty() {
            continue;
        }
        if let Some((_, cur)) = existing.fields.iter_mut().find(|(t, _)| t == tag) {
            cur.clone_from(val);
        } else {
            existing.fields.push((*tag, val.clone()));
        }
    }
    if !incoming.groups.is_empty() {
        existing.groups.clone_from(&incoming.groups);
        existing.multileg |= incoming.multileg;
    }
}

fn deactivate_trade(trades: &mut [TrackedTrade], exec_ref: &str) {
    if exec_ref.is_empty() {
        return;
    }
    if let Some(found) = trades.iter_mut().rev().find(|t| t.exec_id == exec_ref) {
        found.active = false;
    }
}

fn build_trade(exec_id: &str, raw_qty: &str, raw_px: &str) -> Option<TrackedTrade> {
    if exec_id.is_empty() {
        return None;
    }
    let qty = parse_qty(raw_qty).unwrap_or(0);
    let px = parse_signed_decimal(raw_px).unwrap_or(0);
    Some(TrackedTrade {
        exec_id: exec_id.to_owned(),
        qty,
        px,
        raw_qty: raw_qty.to_owned(),
        raw_px: raw_px.to_owned(),
        active: true,
    })
}

fn derived_status(order_qty: Option<u128>, prior_cum: u128) -> &'static str {
    if prior_cum == 0 {
        "0"
    } else if order_qty.is_some_and(|oq| oq <= prior_cum) {
        "2"
    } else {
        "1"
    }
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "2" | "3" | "4" | "8" | "B" | "C")
}

impl Report {
    /// Builds an execution report draft pre-populated from the existing order,
    /// its execution history chain, calculated cumulative/leaves/average fields,
    /// and persisted per-action defaults.
    pub fn draft_populated(
        context: &Context,
        child: Option<usize>,
        action: Action,
        entries: &[Entry],
        defaults: &ExecutionDefaults,
    ) -> Result<PopulatedReport> {
        let mut report = Self::draft(context, child, action)?;
        let state = OrderChainState::from_history(context, child, entries);
        let fallback_terms = if action == Action::PendingReplace {
            state
                .terms_before_row
                .as_ref()
                .or(state.working_terms.as_ref())
        } else {
            state.working_terms.as_ref()
        };

        backfill_from_existing_order(&mut report, context, child, &state, fallback_terms);

        let (prior_cum, prior_notional) = state.prior_totals();
        let order_qty = parse_qty(report.value(38));
        let prior_avg_str = state.prior_avg_str(prior_cum, prior_notional);
        let symbol = if report.value(55).is_empty() {
            report.value(48).to_owned()
        } else {
            report.value(55).to_owned()
        };
        let action_defaults = defaults.for_action(action);
        let fill_px = resolve_fill_price(&report, &state, defaults, &action_defaults, &symbol);

        let calc_base = populate_action_fields(
            &mut report,
            &state,
            &action_defaults,
            &fill_px,
            order_qty,
            prior_cum,
            prior_notional,
            &prior_avg_str,
        );

        if !action_defaults.text.is_empty() && report.value(58).is_empty() {
            report.set(58, &action_defaults.text);
        }

        let summary_hint = build_summary_hint(&calc_base, &state, action);
        Ok(PopulatedReport {
            report,
            calc_base,
            additional: action_defaults.additional,
            symbol,
            summary_hint,
        })
    }

    /// Recalculates dependent fields (`CumQty`, `LeavesQty`, `AvgPx`, and for
    /// `Correct` also `OrdStatus`) when the user edits `LastQty`, `LastPx`,
    /// `OrderQty`, or `CumQty`, without overwriting any field in `manually_edited`.
    pub fn recalculate(&mut self, base: &OrderCalculationBase, manually_edited: &BTreeSet<u32>) {
        let order_qty = parse_qty(self.value(38));
        if self.action.has_trade_values() {
            recalc_trade_report(self, base, order_qty, manually_edited);
            return;
        }
        let cum = parse_qty(self.value(14)).unwrap_or(base.prior_cum);
        if !manually_edited.contains(&151)
            && !matches!(
                self.action,
                Action::Reject
                    | Action::Cancel
                    | Action::Expire
                    | Action::DoneForDay
                    | Action::Calculated
                    | Action::RejectCancel
                    | Action::RejectReplace
            )
            && let Some(oq) = order_qty
        {
            self.set(151, format_qty(oq.saturating_sub(cum)));
        }
        if !manually_edited.contains(&6) && cum == 0 && self.has_field(6) {
            self.set(6, "0");
        }
    }

    pub(super) fn has_field(&self, tag: u32) -> bool {
        self.fields.iter().any(|f| f.tag == tag)
    }
}

fn backfill_from_existing_order(
    report: &mut Report,
    context: &Context,
    child: Option<usize>,
    state: &OrderChainState,
    fallback_terms: Option<&OrderContext>,
) {
    if let Some(assigned) = &state.assigned_order_id {
        report.set(37, assigned);
    } else if report.value(37).is_empty() {
        let fallback_id = if report.action.cancel_reject().is_some()
            && state.origin_entry_id.is_none()
            && context.source != Source::New
        {
            "NONE".to_owned()
        } else {
            state.fallback_order_id(context, child)
        };
        report.set(37, fallback_id);
    }

    let Some(terms) = fallback_terms else {
        if report.value(38).is_empty()
            && let Some(qty) = &state.last_sent_qty
        {
            report.set(38, qty);
        }
        return;
    };

    for tag in [54, 55, 38, 66] {
        if report.value(tag).is_empty() && !terms.value(tag).is_empty() {
            report.set(tag, terms.value(tag));
        }
    }
    if report.value(38).is_empty()
        && let Some(qty) = &state.last_sent_qty
    {
        report.set(38, qty);
    }

    if report.action.cancel_reject().is_none() {
        for tag in [
            22, 48, 65, 167, 200, 201, 202, 205, 206, 207, 223, 231, 460, 461, 541, 762, 1, 15, 40,
            44, 59, 99, 126, 152, 432, 468, 442,
        ] {
            let val = terms.value(tag);
            if val.is_empty() {
                continue;
            }
            if report.has_field(tag) {
                if report.value(tag).is_empty() {
                    report.set(tag, val);
                }
            } else {
                report.field(tag, val, false, true);
            }
        }
        if report.groups.is_empty() && !terms.groups.is_empty() {
            report.groups.clone_from(&terms.groups);
            report.multileg |= terms.multileg;
        }
    }
}

fn resolve_fill_price(
    report: &Report,
    state: &OrderChainState,
    defaults: &ExecutionDefaults,
    action_defaults: &ExecutionActionDefaults,
    symbol: &str,
) -> String {
    let limit_px = report.value(44).trim();
    if !limit_px.is_empty() {
        return limit_px.to_owned();
    }
    if let Some(px) = state.last_trade_px() {
        return px.to_owned();
    }
    if let Some(px) = defaults.symbol_price(symbol) {
        return px.to_owned();
    }
    if !defaults.last_price.is_empty() {
        return defaults.last_price.clone();
    }
    action_defaults.last_px.clone()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn populate_action_fields(
    report: &mut Report,
    state: &OrderChainState,
    action_defaults: &ExecutionActionDefaults,
    fill_px: &str,
    order_qty: Option<u128>,
    prior_cum: u128,
    prior_notional: i128,
    prior_avg_str: &str,
) -> OrderCalculationBase {
    use Action::{
        Acknowledge, Bust, Calculated, Cancel, Correct, DoneForDay, Expire, FullFill, PartialFill,
        PendingCancel, PendingNew, PendingReplace, Reject, RejectCancel, RejectReplace, Replace,
        Restate, Status, Stopped, Suspended,
    };

    let prior_cum_str = format_qty(prior_cum);
    let prior_leaves = order_qty.map(|oq| oq.saturating_sub(prior_cum));
    let prior_leaves_str = prior_leaves.map_or_default(format_qty);
    let mut calc_base = OrderCalculationBase {
        prior_cum,
        prior_notional,
        prior_avg_px: (prior_cum > 0).then(|| prior_avg_str.to_owned()),
        order_qty,
        has_prior_fills: prior_cum > 0,
    };

    match report.action {
        Reject => {
            report.set(14, &prior_cum_str);
            report.set(151, "0");
            report.set(6, prior_avg_str);
            if !action_defaults.ord_rej_reason.is_empty() {
                report.set(103, &action_defaults.ord_rej_reason);
            }
        }
        PartialFill => {
            populate_partial_fill(
                report,
                action_defaults,
                fill_px,
                prior_cum,
                prior_notional,
                prior_leaves,
                prior_avg_str,
            );
        }
        FullFill => {
            populate_full_fill(
                report,
                fill_px,
                order_qty,
                prior_cum,
                prior_notional,
                prior_avg_str,
            );
        }
        Cancel => {
            report.set(14, &prior_cum_str);
            report.set(151, "0");
            report.set(6, prior_avg_str);
            if !action_defaults.exec_restatement_reason.is_empty() {
                report.set(378, &action_defaults.exec_restatement_reason);
            }
        }
        // An order that has fills keeps its CumQty and AvgPx: no report lowers them.
        Acknowledge | PendingNew | PendingCancel | PendingReplace | Stopped | Suspended => {
            report.set(14, &prior_cum_str);
            report.set(151, &prior_leaves_str);
            report.set(6, prior_avg_str);
        }
        Replace => {
            let effective_qty = order_qty.map(|oq| oq.max(prior_cum));
            if let Some(eq) = effective_qty
                && order_qty.is_some_and(|oq| oq < prior_cum)
            {
                report.set(38, format_qty(eq));
            }
            let new_leaves = effective_qty.map(|eq| eq.saturating_sub(prior_cum));
            report.set(14, &prior_cum_str);
            if let Some(leaves) = new_leaves {
                report.set(151, format_qty(leaves));
            }
            report.set(6, prior_avg_str);
            if report.value(39).is_empty() {
                report.set(39, derived_status(effective_qty, prior_cum));
            }
        }
        RejectCancel | RejectReplace => {
            report.set(39, state.current_status(order_qty, prior_cum));
            if !action_defaults.cxl_rej_reason.is_empty() {
                report.set(102, &action_defaults.cxl_rej_reason);
            }
        }
        Status => {
            let status = state.current_status(order_qty, prior_cum);
            report.set(39, status);
            report.set(14, &prior_cum_str);
            if is_terminal_status(status) {
                report.set(151, "0");
            } else {
                report.set(151, &prior_leaves_str);
            }
            report.set(6, prior_avg_str);
        }
        Expire | DoneForDay | Calculated => {
            report.set(14, &prior_cum_str);
            report.set(151, "0");
            report.set(6, prior_avg_str);
        }
        Restate => {
            report.set(39, state.current_status(order_qty, prior_cum));
            report.set(14, &prior_cum_str);
            report.set(151, &prior_leaves_str);
            report.set(6, prior_avg_str);
            let reason = if action_defaults.exec_restatement_reason.is_empty() {
                "4"
            } else {
                &action_defaults.exec_restatement_reason
            };
            report.set(378, reason);
        }
        Correct => {
            populate_correct(
                report,
                state,
                fill_px,
                order_qty,
                prior_cum,
                prior_notional,
                prior_avg_str,
                &mut calc_base,
            );
        }
        Bust => {
            populate_bust(report, state, order_qty, prior_cum, prior_notional);
        }
    }

    calc_base
}

fn populate_partial_fill(
    report: &mut Report,
    action_defaults: &ExecutionActionDefaults,
    fill_px: &str,
    prior_cum: u128,
    prior_notional: i128,
    prior_leaves: Option<u128>,
    prior_avg_str: &str,
) {
    if !fill_px.is_empty() {
        report.set(31, fill_px);
    }
    let Some(remaining) = prior_leaves else {
        return;
    };
    let Some(last_qty) = default_partial_qty(remaining, &action_defaults.last_qty) else {
        report.set(14, format_qty(prior_cum));
        report.set(151, format_qty(remaining));
        report.set(6, prior_avg_str);
        return;
    };
    let new_cum = prior_cum.saturating_add(last_qty);
    let new_leaves = remaining - last_qty;
    report.set(32, format_qty(last_qty));
    report.set(14, format_qty(new_cum));
    report.set(151, format_qty(new_leaves));
    if let Some(px) = parse_signed_decimal(fill_px) {
        let avg = compute_weighted_avg(prior_notional, last_qty, px, new_cum)
            .map_or_else(|| fill_px.to_owned(), format_signed_decimal);
        report.set(6, avg);
    } else if prior_cum > 0 {
        report.set(6, prior_avg_str);
    }
}

fn populate_full_fill(
    report: &mut Report,
    fill_px: &str,
    order_qty: Option<u128>,
    prior_cum: u128,
    prior_notional: i128,
    prior_avg_str: &str,
) {
    if !fill_px.is_empty() {
        report.set(31, fill_px);
    }
    let Some(oq) = order_qty else {
        let raw_qty = report.value(38).to_owned();
        if !raw_qty.is_empty() && prior_cum == 0 {
            report.set(14, &raw_qty);
            report.set(32, &raw_qty);
            report.set(151, "0");
            if !fill_px.is_empty() {
                report.set(6, fill_px);
            }
        }
        return;
    };
    let remaining = oq.saturating_sub(prior_cum);
    report.set(14, format_qty(oq));
    report.set(151, "0");
    if remaining > 0 {
        report.set(32, format_qty(remaining));
        if let Some(px) = parse_signed_decimal(fill_px) {
            let avg = compute_weighted_avg(prior_notional, remaining, px, oq)
                .map_or_else(|| fill_px.to_owned(), format_signed_decimal);
            report.set(6, avg);
        }
    } else {
        report.set(6, prior_avg_str);
    }
}

#[allow(clippy::too_many_arguments)]
fn populate_correct(
    report: &mut Report,
    state: &OrderChainState,
    fill_px: &str,
    order_qty: Option<u128>,
    prior_cum: u128,
    prior_notional: i128,
    prior_avg_str: &str,
    calc_base: &mut OrderCalculationBase,
) {
    if let Some(trade) = state.target_trade() {
        if report.value(19).is_empty() {
            report.set(19, &trade.exec_id);
        }
        report.set(32, &trade.raw_qty);
        report.set(
            31,
            if trade.raw_px.is_empty() {
                fill_px
            } else {
                &trade.raw_px
            },
        );
        let base_cum = prior_cum.saturating_sub(trade.qty);
        let trade_notional = i128::try_from(trade.qty)
            .ok()
            .and_then(|q| q.checked_mul(trade.px))
            .unwrap_or(0);
        let base_notional = if base_cum == 0 {
            0
        } else {
            prior_notional.saturating_sub(trade_notional)
        };
        calc_base.prior_cum = base_cum;
        calc_base.prior_notional = base_notional;
    } else if !fill_px.is_empty() {
        report.set(31, fill_px);
    }
    report.set(14, format_qty(prior_cum));
    if let Some(oq) = order_qty {
        report.set(151, format_qty(oq.saturating_sub(prior_cum)));
    }
    report.set(6, prior_avg_str);
    report.set(39, derived_status(order_qty, prior_cum));
}

fn populate_bust(
    report: &mut Report,
    state: &OrderChainState,
    order_qty: Option<u128>,
    prior_cum: u128,
    prior_notional: i128,
) {
    if let Some(trade) = state.target_trade() {
        if report.value(19).is_empty() {
            report.set(19, &trade.exec_id);
        }
        let new_cum = prior_cum.saturating_sub(trade.qty);
        let trade_notional = i128::try_from(trade.qty)
            .ok()
            .and_then(|q| q.checked_mul(trade.px))
            .unwrap_or(0);
        let new_notional = if new_cum == 0 {
            0
        } else {
            prior_notional.saturating_sub(trade_notional)
        };
        report.set(14, format_qty(new_cum));
        if let Some(oq) = order_qty {
            report.set(151, format_qty(oq.saturating_sub(new_cum)));
        }
        let avg = weighted_avg_px(new_notional, new_cum)
            .map_or_else(|| "0".into(), format_signed_decimal);
        report.set(6, avg);
        report.set(39, if new_cum > 0 { "1" } else { "0" });
    } else {
        let qty_str = report.value(38).to_owned();
        report.set(14, "0");
        report.set(151, qty_str);
        report.set(6, "0");
        report.set(39, "0");
    }
}

fn recalc_trade_report(
    report: &mut Report,
    base: &OrderCalculationBase,
    order_qty: Option<u128>,
    manually_edited: &BTreeSet<u32>,
) {
    let Some(last_qty) = parse_qty(report.value(32)) else {
        return;
    };
    let new_cum = base.prior_cum.saturating_add(last_qty);
    if !manually_edited.contains(&14) {
        report.set(14, format_qty(new_cum));
    }
    if !manually_edited.contains(&151) {
        if report.action == Action::FullFill {
            report.set(151, "0");
        } else if let Some(oq) = order_qty {
            report.set(151, format_qty(oq.saturating_sub(new_cum)));
        }
    }
    if !manually_edited.contains(&6)
        && let Some(px) = parse_signed_decimal(report.value(31))
        && let Some(avg) = compute_weighted_avg(base.prior_notional, last_qty, px, new_cum)
    {
        report.set(6, format_signed_decimal(avg));
    }
    if report.action == Action::Correct && !manually_edited.contains(&39) {
        report.set(39, derived_status(order_qty, new_cum));
    }
}

fn build_summary_hint(
    calc_base: &OrderCalculationBase,
    state: &OrderChainState,
    action: Action,
) -> Option<String> {
    if !calc_base.has_prior_fills {
        return None;
    }
    let avg = calc_base.prior_avg_px.as_deref().unwrap_or("0");
    let total = calc_base.order_qty.map(format_qty);
    let prior_cum = format_qty(state.prior_totals().0);
    if matches!(
        action,
        Action::PartialFill
            | Action::FullFill
            | Action::Cancel
            | Action::Replace
            | Action::Status
            | Action::Restate
            | Action::Correct
            | Action::Bust
    ) {
        return Some(match total {
            Some(qty) => format!("Order state: filled {prior_cum}/{qty} · prior AvgPx {avg}"),
            None => format!("Order state: filled {prior_cum} · prior AvgPx {avg}"),
        });
    }
    None
}

pub(crate) fn default_partial_qty(remaining: u128, saved_last_qty: &str) -> Option<u128> {
    if remaining == 0 {
        return None;
    }
    if let Some(saved) = parse_qty(saved_last_qty)
        && saved > 0
        && saved < remaining
    {
        return Some(saved);
    }
    if remaining >= 2 * DEC_SCALE {
        let half_whole = (remaining / DEC_SCALE) / 2;
        return Some(half_whole * DEC_SCALE);
    }
    let half = remaining / 2;
    (half > 0).then_some(half)
}

fn compute_weighted_avg(
    prior_notional: i128,
    fill_qty: u128,
    fill_px: i128,
    total_cum: u128,
) -> Option<i128> {
    if total_cum == 0 {
        return Some(0);
    }
    let add = i128::try_from(fill_qty).ok()?.checked_mul(fill_px)?;
    let notional = prior_notional.checked_add(add)?;
    weighted_avg_px(notional, total_cum)
}

fn weighted_avg_px(notional: i128, cum_qty: u128) -> Option<i128> {
    if cum_qty == 0 {
        return Some(0);
    }
    let denom = i128::try_from(cum_qty).ok()?;
    let half = denom / 2;
    let adjusted = if notional >= 0 {
        notional.checked_add(half)?
    } else {
        notional.checked_sub(half)?
    };
    Some(adjusted / denom)
}

pub(crate) fn parse_qty(text: &str) -> Option<u128> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.starts_with('+') {
        return None;
    }
    let (whole_s, frac_s) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    let frac_trimmed = frac_s.trim_end_matches('0');
    if (whole_s.is_empty() && frac_s.is_empty())
        || !whole_s.bytes().all(|b| b.is_ascii_digit())
        || !frac_s.bytes().all(|b| b.is_ascii_digit())
        || frac_trimmed.len() > 6
    {
        return None;
    }
    let whole: u128 = if whole_s.is_empty() {
        0
    } else {
        whole_s.parse().ok()?
    };
    let mut frac: u128 = 0;
    for b in frac_trimmed.bytes() {
        frac = frac * 10 + u128::from(b - b'0');
    }
    for _ in frac_trimmed.len()..6 {
        frac *= 10;
    }
    whole.checked_mul(DEC_SCALE)?.checked_add(frac)
}

pub(crate) fn parse_signed_decimal(text: &str) -> Option<i128> {
    let trimmed = text.trim();
    let (neg, rest) = if let Some(stripped) = trimmed.strip_prefix('-') {
        (true, stripped)
    } else {
        (false, trimmed)
    };
    let mag = i128::try_from(parse_qty(rest)?).ok()?;
    Some(if neg { -mag } else { mag })
}

pub(crate) fn format_qty(value: u128) -> String {
    let whole = value / DEC_SCALE;
    let frac = value % DEC_SCALE;
    if frac == 0 {
        return whole.to_string();
    }
    let frac_str = format!("{frac:06}");
    format!("{whole}.{}", frac_str.trim_end_matches('0'))
}

pub(crate) fn format_signed_decimal(value: i128) -> String {
    let neg = value < 0;
    let mag = value.unsigned_abs();
    let whole = mag / DEC_SCALE_I128.unsigned_abs();
    let frac = mag % DEC_SCALE_I128.unsigned_abs();
    let prefix = if neg && (whole != 0 || frac != 0) {
        "-"
    } else {
        ""
    };
    if frac == 0 {
        return format!("{prefix}{whole}");
    }
    let frac_str = format!("{frac:06}");
    format!("{prefix}{whole}.{}", frac_str.trim_end_matches('0'))
}
