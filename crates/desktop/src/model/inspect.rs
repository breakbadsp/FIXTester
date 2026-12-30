use std::collections::BTreeMap;

use fix_codec::{Fields, GroupDef, UtcMillis};

use super::execution::Action;
use super::extract_customer;
use crate::dialect::Dialect;
use crate::status::{self, OrdStatus, Tone, Unreported};
use crate::store::{Direction, Entry, escape};
use fix_dict::Version;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Normal,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct Diagnosis {
    pub title: String,
    pub severity: Severity,
    pub ref_seq: Option<String>,
    pub ref_tag: Option<(u32, &'static str)>,
    pub reason: Option<String>,
    pub text: Option<String>,
    pub orig_cl_ord_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum FieldNode {
    Scalar {
        tag: u32,
        name: &'static str,
        value: String,
        highlight: bool,
    },
    Group {
        count_tag: u32,
        name: &'static str,
        count: String,
        entries: Vec<Vec<FieldNode>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Same,
    Changed,
    Added,
    Removed,
}

#[derive(Debug, Clone)]
pub struct DiffRow {
    pub tag: u32,
    pub name: &'static str,
    pub left: String,
    pub right: String,
    pub kind: DiffKind,
}

#[derive(Debug, Clone)]
pub struct MessageDiff {
    pub base_entry_id: i64,
    pub base_label: String,
    pub rows: Vec<DiffRow>,
}

#[derive(Debug, Clone)]
pub struct BlotterOrder {
    pub root_cl_ord_id: String,
    pub latest_cl_ord_id: String,
    pub latest_order_entry_id: i64,
    /// Latest accepted working order entry (`D`/`AB`, or accepted `G`/`AC`).
    pub working_order_entry_id: i64,
    /// Latest Replace request (`G`/`AC`) entry in this chain, if any.
    pub latest_replace_entry_id: Option<i64>,
    /// Latest Cancel request (`F`) entry in this chain, if any.
    pub latest_cancel_entry_id: Option<i64>,
    /// Latest sent fill/correction (`8`) entry in this chain, if any.
    pub latest_trade_entry_id: Option<i64>,
    /// MsgType (`G`, `AC`, or `F`) of an unanswered incoming request, for UI hints.
    pub pending_incoming_kind: Option<String>,
    pub latest_entry_id: i64,
    pub symbol: String,
    pub customer: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub price: String,
    pub cum_qty: String,
    pub leaves_qty: String,
    /// The state before the first report; the status shows OrdStatus after it.
    pub unreported: Unreported,
    pub incoming: bool,
    pub multileg: bool,
    pub mleg_asset: Option<String>,
    pub chain_entry_ids: Vec<i64>,
    /// OrderID (37) from the latest report that has it.
    pub order_id: String,
    /// OrigClOrdID (41) from the latest message that has it.
    pub orig_cl_ord_id: String,
    pub account: String,
    pub tif: String,
    /// Raw OrdStatus (39) code from the latest report; empty before the first report.
    pub ord_status: String,
    pub exec_type: String,
    pub avg_px: String,
    /// LastPx (31) of the latest message of the chain; empty when it has none.
    pub last_px: String,
    /// Text (58) of the latest message of the chain; empty when it has none.
    pub text: String,
    pub first_time: UtcMillis,
    pub last_time: UtcMillis,
    /// ClOrdID of a sent Cancel or Replace that has no report or reject yet.
    pub pending_request: Option<String>,
}

impl BlotterOrder {
    /// Label and tone of the Status column.
    pub fn status(&self) -> (&str, Tone) {
        status::order_status(&self.ord_status, self.unreported)
    }

    /// Best history entry to draft a receiver execution response for `action`,
    /// falling back cleanly so negative/unsolicited tests always work.
    pub fn target_entry_for(&self, action: Action) -> i64 {
        match action {
            Action::Replace | Action::RejectReplace | Action::PendingReplace => self
                .latest_replace_entry_id
                .unwrap_or(self.latest_order_entry_id),
            Action::Cancel | Action::RejectCancel | Action::PendingCancel => self
                .latest_cancel_entry_id
                .unwrap_or(self.working_order_entry_id),
            Action::Correct | Action::Bust => self
                .latest_trade_entry_id
                .unwrap_or(self.working_order_entry_id),
            _ => self.working_order_entry_id,
        }
    }
}

/// The history rows of the order whose root ClOrdID is `root`; `None` when no order has it.
pub fn chain_rows(orders: &[BlotterOrder], root: &str) -> Option<Vec<i64>> {
    orders
        .iter()
        .find(|order| order.root_cl_ord_id == root)
        .map(|order| order.chain_entry_ids.clone())
}

/// The rows of the order chain to export, or an error when no order has `root` any more: an
/// export never widens to every row.
pub fn export_chain_rows(orders: &[BlotterOrder], root: &str) -> crate::Result<Vec<i64>> {
    chain_rows(orders, root).ok_or_else(|| {
        crate::invalid("The order of the chain filter is no longer known. Nothing was exported.")
    })
}

pub fn is_heartbeat(row: &Entry) -> bool {
    row.kind == "0"
}

pub fn entry_severity(dialect: impl Into<Dialect>, row: &Entry) -> Severity {
    let dialect = dialect.into();
    let orders = dialect.standard_orders();
    if row.kind == "3" || (orders && matches!(row.kind.as_str(), "j" | "9")) {
        return Severity::Error;
    }
    if row.status == "Automation skipped" {
        return Severity::Warning;
    }
    if !matches!(row.status.as_str(), "Sent" | "Received") && !row.status.is_empty() {
        return if row.status == "Unconfirmed" {
            Severity::Warning
        } else {
            Severity::Error
        };
    }
    if matches!(row.kind.as_str(), "2" | "4") {
        return Severity::Warning;
    }
    if row.kind == "8" && orders {
        let mut decoder = dialect.decoder();
        if let Ok(msg) = decoder.decode(&row.raw) {
            let fields = msg.fields();
            let ord_status = fields.get(39);
            let exec_type = fields.get(150);
            if ord_status == Some(b"8") || exec_type == Some(b"8") {
                return Severity::Error;
            }
            if matches!(ord_status, Some(b"6" | b"A" | b"E"))
                || matches!(exec_type, Some(b"6" | b"A" | b"E" | b"G" | b"H"))
            {
                return Severity::Warning;
            }
            if matches!(ord_status, Some(b"0" | b"1" | b"2" | b"4" | b"5"))
                || matches!(exec_type, Some(b"0" | b"1" | b"2" | b"4" | b"5" | b"F"))
            {
                return Severity::Success;
            }
        }
    }
    Severity::Normal
}

/// The badge of a timeline message. An execution report shows its OrdStatus.
pub fn entry_badge(dialect: impl Into<Dialect>, row: &Entry) -> Option<(&'static str, Tone)> {
    let dialect = dialect.into();
    if row.status == "Automation skipped" {
        return Some(("AUTO SKIP", Tone::Warning));
    }
    if !matches!(row.status.as_str(), "Sent" | "Received") && !row.status.is_empty() {
        let tone = if entry_severity(dialect, row) == Severity::Warning {
            Tone::Warning
        } else {
            Tone::Negative
        };
        return Some(("FAULT", tone));
    }
    match row.kind.as_str() {
        "3" => Some(("SESS REJ", Tone::Negative)),
        "8" | "9" | "j" if !dialect.standard_orders() => None,
        "j" => Some(("BIZ REJ", Tone::Negative)),
        "9" => Some(("CXL REJ", Tone::Negative)),
        "2" => Some(("RESEND", Tone::Warning)),
        "4" => Some(("SEQ RST", Tone::Warning)),
        "8" => exec_report_badge(dialect, row),
        _ => None,
    }
}

fn exec_report_badge(dialect: Dialect, row: &Entry) -> Option<(&'static str, Tone)> {
    let mut decoder = dialect.decoder();
    let msg = decoder.decode(&row.raw).ok()?;
    let fields = msg.fields();
    match fields.get(150) {
        Some(b"H") => return Some(("BUST", Tone::Warning)),
        Some(b"G") => return Some(("CORRECT", Tone::Warning)),
        Some(b"8") => return Some(OrdStatus::Rejected.status()),
        _ => {}
    }
    let value = std::str::from_utf8(fields.get(39)?).ok()?;
    OrdStatus::from_key(value).map(OrdStatus::status)
}

pub fn format_pipe(raw: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut text = String::with_capacity(raw.len());
    for &byte in raw {
        match byte {
            0x01 => text.push('|'),
            32..=126 => text.push(char::from(byte)),
            _ => {
                let _ = write!(text, "\\x{byte:02X}");
            }
        }
    }
    text
}

pub fn diagnose(dialect: impl Into<Dialect>, row: &Entry) -> Option<Diagnosis> {
    let dialect = dialect.into();
    let severity = entry_severity(dialect, row);
    if !matches!(severity, Severity::Error | Severity::Warning) {
        return None;
    }
    if row.status == "Automation skipped" {
        return Some(Diagnosis {
            title: "Automation skipped — manual action required".into(),
            severity: Severity::Warning,
            ref_seq: None,
            ref_tag: None,
            reason: Some(row.summary.clone()),
            text: None,
            orig_cl_ord_id: None,
        });
    }
    let mut decoder = dialect.decoder();
    let Ok(msg) = decoder.decode(&row.raw) else {
        return Some(Diagnosis {
            title: format!("Frame issue: {}", row.status),
            severity,
            ref_seq: None,
            ref_tag: None,
            reason: None,
            text: Some(row.summary.clone()),
            orig_cl_ord_id: None,
        });
    };
    let fields = msg.fields();
    let dict = dialect.dictionary();
    let str_tag = |tag| {
        fields
            .get(tag)
            .and_then(|v| std::str::from_utf8(v).ok())
            .map(ToOwned::to_owned)
    };
    let ref_tag = str_tag(371)
        .and_then(|s| s.parse::<u32>().ok())
        .map(|num| (num, dict.field(num).map_or("Custom", |f| f.name)));
    let reason = [373, 102, 103, 380].into_iter().find_map(|tag| {
        let raw = fields.get(tag)?;
        let field_name = dict.field(tag).map_or("Reason", |f| f.name);
        Some(format!(
            "{field_name} ({tag}) = {}",
            enum_label(dialect, tag, raw)
        ))
    });
    let title = match row.kind.as_str() {
        "3" => "Session Reject (35=3)".into(),
        "j" => "Business Message Reject (35=j)".into(),
        "9" => "Order Cancel Reject (35=9)".into(),
        "8" => match fields.get(150) {
            Some(b"H") => "Trade Bust (ExecType=H)".into(),
            Some(b"G") => "Trade Correction (ExecType=G)".into(),
            _ => "Order Rejected (35=8 · OrdStatus=8)".into(),
        },
        _ => format!("{} ({})", row.status, row.kind),
    };
    Some(Diagnosis {
        title,
        severity,
        ref_seq: str_tag(45),
        ref_tag,
        reason,
        text: str_tag(58),
        orig_cl_ord_id: str_tag(41).or_else(|| str_tag(11)),
    })
}

pub fn decode_tree(
    dialect: impl Into<Dialect>,
    raw: &[u8],
    highlight_tag: Option<u32>,
) -> Option<Vec<FieldNode>> {
    let dialect = dialect.into();
    let mut decoder = dialect.decoder();
    let msg = decoder.decode(raw).ok()?;
    let dict = dialect.dictionary();
    let kind = std::str::from_utf8(msg.msg_type()).unwrap_or_default();
    let def = dict.message(kind);
    let mut cursor = msg.fields();
    let mut nodes = Vec::new();
    while let Some((tag, val)) = cursor.iter().next() {
        if let Some(group_def) = def.and_then(|m| m.body.group(tag))
            && let Some((node, consumed)) = decode_group(dialect, cursor, group_def, highlight_tag)
        {
            nodes.push(node);
            cursor = cursor.skip(consumed);
            continue;
        }
        nodes.push(scalar_node(dialect, tag, val, highlight_tag));
        cursor = cursor.skip(1);
    }
    Some(nodes)
}

fn decode_group(
    dialect: Dialect,
    fields: Fields<'_>,
    def: &GroupDef<'_>,
    highlight_tag: Option<u32>,
) -> Option<(FieldNode, usize)> {
    let group = fields.group(def).ok()??;
    let dict = dialect.dictionary();
    let count = fields.iter().next().map_or_default(|(_, raw)| escape(raw));
    let mut entries = Vec::new();
    let mut consumed = 1;
    for entry in group.entries() {
        consumed += entry.len();
        let mut children = Vec::new();
        for (tag, val) in entry.iter() {
            children.push(scalar_node(dialect, tag, val, highlight_tag));
        }
        entries.push(children);
    }
    Some((
        FieldNode::Group {
            count_tag: def.count_tag,
            name: dict.field(def.count_tag).map_or("Group", |f| f.name),
            count,
            entries,
        },
        consumed,
    ))
}

fn scalar_node(dialect: Dialect, tag: u32, raw: &[u8], highlight_tag: Option<u32>) -> FieldNode {
    let dict = dialect.dictionary();
    FieldNode::Scalar {
        tag,
        name: dict.field(tag).map_or("Custom", |f| f.name),
        value: enum_label(dialect, tag, raw),
        highlight: highlight_tag == Some(tag),
    }
}

pub fn enum_label(dialect: impl Into<Dialect>, tag: u32, value: &[u8]) -> String {
    let raw = escape(value);
    let name = dialect.into().dictionary().field(tag).and_then(|def| {
        def.values
            .iter()
            .find(|item| item.value.as_bytes() == value)
    });
    name.map_or_else(|| raw.clone(), |item| format!("{raw}  {}", item.name))
}

pub fn diff_against_chain(
    dialect: impl Into<Dialect>,
    row: &Entry,
    entries: &[Entry],
) -> Option<MessageDiff> {
    let dialect = dialect.into();
    let mut decoder = dialect.decoder();
    let current = decoder.decode(&row.raw).ok()?;
    let fields = current.fields();
    // A session Reject always refers to a message with tag 45.
    let orders = dialect.standard_orders();
    let text = |tag: u32| {
        fields
            .get(tag)
            .filter(|_| orders || (tag == 45 && row.kind == "3"))
            .and_then(|v| std::str::from_utf8(v).ok())
    };

    let base = find_base_entry(dialect, row, entries, text(45), text(41), text(11))?;
    let mut base_dec = dialect.decoder();
    let base_msg = base_dec.decode(&base.raw).ok()?;
    let rows = build_diff_rows(dialect, base_msg.fields(), fields);
    let base_name = dialect
        .dictionary()
        .message(&base.kind)
        .map_or(base.kind.as_str(), |m| m.name);
    Some(MessageDiff {
        base_entry_id: base.id,
        base_label: format!("Seq {} · {base_name}", base.seq),
        rows,
    })
}

fn find_base_entry<'a>(
    dialect: Dialect,
    row: &Entry,
    entries: &'a [Entry],
    ref_seq: Option<&str>,
    orig_id: Option<&str>,
    cl_id: Option<&str>,
) -> Option<&'a Entry> {
    let mut decoder = dialect.decoder();
    if let Some(seq) = ref_seq {
        let wanted_dir = if row.direction == Direction::Received {
            Direction::Sent
        } else {
            Direction::Received
        };
        if let Some(found) = entries
            .iter()
            .find(|e| e.id < row.id && e.direction == wanted_dir && e.seq == seq)
        {
            return Some(found);
        }
    }
    for candidate in entries.iter().filter(|e| e.id < row.id) {
        if !matches!(candidate.kind.as_str(), "D" | "G" | "F") {
            continue;
        }
        let Ok(msg) = decoder.decode(&candidate.raw) else {
            continue;
        };
        let cand_id = msg
            .fields()
            .get(11)
            .and_then(|v| std::str::from_utf8(v).ok());
        if orig_id.is_some() && cand_id == orig_id {
            return Some(candidate);
        }
        if row.kind == "8" && cl_id.is_some() && cand_id == cl_id {
            return Some(candidate);
        }
    }
    None
}

fn build_diff_rows(dialect: Dialect, left: Fields<'_>, right: Fields<'_>) -> Vec<DiffRow> {
    let dict = dialect.dictionary();
    let skip = |tag: u32| matches!(tag, 8 | 9 | 10 | 34 | 49 | 52 | 56 | 60);
    let mut left_map: BTreeMap<u32, String> = BTreeMap::new();
    for (tag, val) in left.iter() {
        if !skip(tag) {
            left_map
                .entry(tag)
                .or_insert_with(|| enum_label(dialect, tag, val));
        }
    }
    let mut right_map: BTreeMap<u32, String> = BTreeMap::new();
    for (tag, val) in right.iter() {
        if !skip(tag) {
            right_map
                .entry(tag)
                .or_insert_with(|| enum_label(dialect, tag, val));
        }
    }
    let mut all_tags: Vec<u32> = left_map.keys().chain(right_map.keys()).copied().collect();
    all_tags.sort_unstable();
    all_tags.dedup();
    all_tags
        .into_iter()
        .map(|tag| {
            let l = left_map.get(&tag).cloned().unwrap_or_default();
            let r = right_map.get(&tag).cloned().unwrap_or_default();
            let kind = match (l.is_empty(), r.is_empty()) {
                (false, true) => DiffKind::Removed,
                (true, false) => DiffKind::Added,
                _ if l == r => DiffKind::Same,
                _ => DiffKind::Changed,
            };
            DiffRow {
                tag,
                name: dict.field(tag).map_or("Custom", |f| f.name),
                left: l,
                right: r,
                kind,
            }
        })
        .collect()
}

/// The orders of the session. It is empty when the dictionary gives the order messages another
/// meaning.
#[allow(clippy::too_many_lines)]
pub fn build_blotter(dialect: impl Into<Dialect>, entries: &[Entry]) -> Vec<BlotterOrder> {
    let dialect = dialect.into();
    if !dialect.standard_orders() {
        return Vec::new();
    }
    let mut chains: Vec<BlotterOrder> = Vec::new();
    let mut working: Vec<WorkingOrderState> = Vec::new();
    let mut id_to_chain: BTreeMap<String, usize> = BTreeMap::new();
    // (sent, MsgSeqNum) of the newest order message with that number, for rejects.
    let mut seq_to_chain: BTreeMap<(bool, &str), usize> = BTreeMap::new();
    let mut decoder = dialect.decoder();

    for row in entries.iter().rev() {
        let reject = matches!(row.kind.as_str(), "3" | "j");
        if !reject && !matches!(row.kind.as_str(), "D" | "AB" | "G" | "AC" | "F" | "8" | "9") {
            continue;
        }
        let Ok(msg) = decoder.decode(&row.raw) else {
            continue;
        };
        let fields = msg.fields();
        if reject {
            let text = |tag| fields.get(tag).and_then(|v| std::str::from_utf8(v).ok());
            // A reject refers to a message of the other direction.
            let referenced_sent = row.direction == Direction::Received;
            let chain = text(45)
                .and_then(|seq| seq_to_chain.get(&(referenced_sent, seq)))
                .or_else(|| text(379).and_then(|id| id_to_chain.get(id)));
            if let Some(&idx) = chain {
                chains[idx].chain_entry_ids.push(row.id);
            }
            continue;
        }
        let str_val = |tag| {
            fields
                .get(tag)
                .and_then(|v| std::str::from_utf8(v).ok())
                .unwrap_or_default()
                .to_owned()
        };
        let cl_id = str_val(11);
        let orig_id = str_val(41);
        if cl_id.is_empty() && orig_id.is_empty() {
            continue;
        }
        let existing = (!orig_id.is_empty())
            .then(|| id_to_chain.get(&orig_id).copied())
            .flatten()
            .or_else(|| {
                (!cl_id.is_empty())
                    .then(|| id_to_chain.get(&cl_id).copied())
                    .flatten()
            });

        if matches!(row.kind.as_str(), "D" | "AB") && existing.is_none() {
            let idx = chains.len();
            let order = new_blotter_order(dialect, row, msg, &cl_id, str_val);
            working.push(WorkingOrderState {
                entry_id: order.working_order_entry_id,
                cl_ord_id: order.latest_cl_ord_id.clone(),
                quantity: order.quantity.clone(),
                price: order.price.clone(),
                pending_replace_cl_ord_id: None,
                pending_cancel_cl_ord_id: None,
            });
            chains.push(order);
            id_to_chain.insert(cl_id, idx);
            seq_to_chain.insert((row.direction == Direction::Sent, &row.seq), idx);
        } else if let Some(idx) = existing {
            seq_to_chain.insert((row.direction == Direction::Sent, &row.seq), idx);
            apply_chain_update(
                dialect,
                &mut chains[idx],
                &mut working[idx],
                &mut id_to_chain,
                idx,
                row,
                &cl_id,
                str_val,
            );
        }
    }
    chains.reverse();
    chains
}

struct WorkingOrderState {
    entry_id: i64,
    cl_ord_id: String,
    quantity: String,
    price: String,
    pending_replace_cl_ord_id: Option<String>,
    pending_cancel_cl_ord_id: Option<String>,
}

fn new_blotter_order(
    dialect: Dialect,
    row: &Entry,
    msg: fix_codec::Message<'_>,
    cl_id: &str,
    str_val: impl Fn(u32) -> String,
) -> BlotterOrder {
    let qty = str_val(38);
    let ord_type = str_val(40);
    let price = if ord_type == "1" {
        "MKT".into()
    } else {
        str_val(44)
    };
    let unreported = if row.status == "Automation skipped" {
        Unreported::AutomationSkipped
    } else if row.direction == Direction::Received {
        Unreported::Incoming
    } else {
        Unreported::Sent
    };
    let multileg = row.kind == "AB";
    let mleg_asset = multileg.then(|| {
        super::multileg::MultilegTicket::from_sent(
            super::multileg::MultilegAction::New,
            dialect.version(),
            msg,
        )
        .map_or_else(|_| "options".to_owned(), |t| t.asset_class.key().to_owned())
    });
    BlotterOrder {
        root_cl_ord_id: cl_id.to_owned(),
        latest_cl_ord_id: cl_id.to_owned(),
        latest_order_entry_id: row.id,
        working_order_entry_id: row.id,
        latest_replace_entry_id: None,
        latest_cancel_entry_id: None,
        latest_trade_entry_id: None,
        pending_incoming_kind: None,
        latest_entry_id: row.id,
        symbol: str_val(55),
        customer: extract_customer(dialect.version(), msg),
        side: str_val(54),
        order_type: ord_type,
        quantity: qty.clone(),
        price,
        cum_qty: "0".into(),
        leaves_qty: qty,
        unreported,
        incoming: row.direction == Direction::Received,
        multileg,
        mleg_asset,
        chain_entry_ids: vec![row.id],
        order_id: String::new(),
        orig_cl_ord_id: String::new(),
        account: str_val(1),
        tif: str_val(59),
        ord_status: String::new(),
        exec_type: String::new(),
        avg_px: String::new(),
        last_px: String::new(),
        text: str_val(58),
        first_time: row.time,
        last_time: row.time,
        pending_request: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_chain_update(
    dialect: Dialect,
    order: &mut BlotterOrder,
    working: &mut WorkingOrderState,
    id_to_chain: &mut BTreeMap<String, usize>,
    idx: usize,
    row: &Entry,
    cl_id: &str,
    str_val: impl Fn(u32) -> String,
) {
    order.latest_entry_id = row.id;
    order.last_time = row.time;
    order.chain_entry_ids.push(row.id);
    let request = matches!(row.kind.as_str(), "F" | "G" | "AC");
    if request && row.direction == Direction::Sent && !cl_id.is_empty() {
        order.pending_request = Some(cl_id.to_owned());
    } else if matches!(row.kind.as_str(), "8" | "9")
        && order.pending_request.as_deref() == Some(cl_id)
    {
        order.pending_request = None;
    }
    if request && row.direction == Direction::Received {
        order.pending_incoming_kind = Some(row.kind.clone());
    }
    let mut latest: Vec<(u32, &mut String)> = vec![
        (37, &mut order.order_id),
        (41, &mut order.orig_cl_ord_id),
        (1, &mut order.account),
        (59, &mut order.tif),
    ];
    if matches!(row.kind.as_str(), "8" | "9") {
        latest.push((39, &mut order.ord_status));
    }
    if row.kind == "8" {
        latest.extend([(150, &mut order.exec_type), (6, &mut order.avg_px)]);
    }
    // Text and LastPx belong to one message: the latest one, even when it has none.
    order.text = str_val(58);
    order.last_px = str_val(31);
    for (tag, target) in latest {
        let val = str_val(tag);
        if !val.is_empty() {
            *target = val;
        }
    }
    if !cl_id.is_empty() {
        id_to_chain.insert(cl_id.to_owned(), idx);
        if matches!(row.kind.as_str(), "G" | "AC") {
            cl_id.clone_into(&mut order.latest_cl_ord_id);
            order.latest_order_entry_id = row.id;
            working.pending_replace_cl_ord_id = Some(cl_id.to_owned());
        } else if row.kind == "F" {
            working.pending_cancel_cl_ord_id = Some(cl_id.to_owned());
        }
    }
    if matches!(row.kind.as_str(), "G" | "AC") {
        order.latest_replace_entry_id = Some(row.id);
        let qty = str_val(38);
        if !qty.is_empty() {
            order.quantity = qty;
        }
        let px = str_val(44);
        if !px.is_empty() {
            order.price = px;
        }
    } else if row.kind == "F" {
        order.latest_cancel_entry_id = Some(row.id);
    } else if row.kind == "8" {
        apply_report_update(dialect, order, working, row, cl_id, &str_val);
    } else if row.kind == "9" {
        apply_cancel_reject_update(order, working, cl_id, &str_val);
    }
}

fn apply_report_update(
    dialect: Dialect,
    order: &mut BlotterOrder,
    working: &mut WorkingOrderState,
    row: &Entry,
    cl_id: &str,
    str_val: &impl Fn(u32) -> String,
) {
    for (tag, target) in [
        (14, &mut order.cum_qty),
        (151, &mut order.leaves_qty),
        (38, &mut order.quantity),
    ] {
        let val = str_val(tag);
        if !val.is_empty() {
            *target = val;
        }
    }
    let exec_type = str_val(150);
    let trans_type = str_val(20);
    let exec_id = str_val(17);
    let is_trade = if dialect.version() == Version::Fix42 {
        matches!(exec_type.as_str(), "1" | "2") && matches!(trans_type.as_str(), "0" | "2")
    } else {
        matches!(exec_type.as_str(), "F" | "G")
    };
    if is_trade && row.direction == Direction::Sent && row.status == "Sent" && !exec_id.is_empty() {
        order.latest_trade_entry_id = Some(row.id);
    }
    if exec_type == "5" {
        if let Some(rpl_id) = order.latest_replace_entry_id {
            order.working_order_entry_id = rpl_id;
            working.entry_id = rpl_id;
        }
        if !cl_id.is_empty() {
            cl_id.clone_into(&mut working.cl_ord_id);
            cl_id.clone_into(&mut order.latest_cl_ord_id);
        }
        let px = str_val(44);
        if !px.is_empty() {
            order.price.clone_from(&px);
        }
        working.quantity.clone_from(&order.quantity);
        working.price.clone_from(&order.price);
        working.pending_replace_cl_ord_id = None;
        if matches!(order.pending_incoming_kind.as_deref(), Some("G" | "AC")) {
            order.pending_incoming_kind = None;
        }
    } else if exec_type == "4" {
        working.pending_cancel_cl_ord_id = None;
        if order.pending_incoming_kind.as_deref() == Some("F") {
            order.pending_incoming_kind = None;
        }
    }
}

fn apply_cancel_reject_update(
    order: &mut BlotterOrder,
    working: &mut WorkingOrderState,
    cl_id: &str,
    str_val: &impl Fn(u32) -> String,
) {
    let rej_to = str_val(434);
    let rejected_replace = rej_to == "2"
        || (!cl_id.is_empty() && working.pending_replace_cl_ord_id.as_deref() == Some(cl_id));
    if rejected_replace {
        order.latest_cl_ord_id.clone_from(&working.cl_ord_id);
        order.latest_order_entry_id = working.entry_id;
        order.quantity.clone_from(&working.quantity);
        order.price.clone_from(&working.price);
        working.pending_replace_cl_ord_id = None;
        if matches!(order.pending_incoming_kind.as_deref(), Some("G" | "AC")) {
            order.pending_incoming_kind = None;
        }
    } else {
        working.pending_cancel_cl_ord_id = None;
        if order.pending_incoming_kind.as_deref() == Some("F") {
            order.pending_incoming_kind = None;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::too_many_lines)]
pub(crate) mod tests {
    use fix_codec::Encoder;

    use super::*;
    use fix_dict::Version;

    /// A stored message with session header tag 34 and `body`.
    pub(crate) fn entry(
        id: i64,
        time: u64,
        direction: Direction,
        kind: &str,
        body: &[(u32, &str)],
    ) -> Entry {
        let mut encoder = Encoder::new(1024);
        let mut message = encoder.start(kind.as_bytes());
        message.field(34, id.to_string().as_bytes());
        for (tag, value) in body {
            message.field(*tag, value.as_bytes());
        }
        let raw = message
            .finish(Version::Fix44.begin_string().as_bytes())
            .unwrap()
            .to_vec();
        Entry {
            id,
            time: UtcMillis(time),
            direction,
            kind: kind.into(),
            seq: id.to_string(),
            summary: String::new(),
            status: match direction {
                Direction::Received => "Received".into(),
                Direction::Sent => "Sent".into(),
            },
            transferred: raw.len(),
            raw,
        }
    }

    /// `build_blotter` reads the store order: newest first.
    pub(crate) fn blotter(mut oldest_first: Vec<Entry>) -> Vec<BlotterOrder> {
        oldest_first.reverse();
        build_blotter(Version::Fix44, &oldest_first)
    }

    #[test]
    fn blotter_order_carries_the_latest_fields_of_its_chain() {
        let (tx, rx) = (Direction::Sent, Direction::Received);
        let orders = blotter(vec![
            entry(
                1,
                1_000,
                tx,
                "D",
                &[
                    (11, "C1"),
                    (1, "ACC1"),
                    (55, "AAPL"),
                    (54, "1"),
                    (38, "100"),
                    (40, "2"),
                    (44, "10.00"),
                    (59, "0"),
                    (58, "first"),
                ],
            ),
            entry(
                2,
                2_000,
                rx,
                "8",
                &[
                    (37, "O1"),
                    (11, "C1"),
                    (39, "0"),
                    (150, "0"),
                    (6, "0"),
                    (14, "0"),
                    (151, "100"),
                ],
            ),
            entry(
                3,
                3_000,
                tx,
                "G",
                &[
                    (11, "C2"),
                    (41, "C1"),
                    (55, "AAPL"),
                    (54, "1"),
                    (38, "100"),
                    (40, "2"),
                    (44, "10.05"),
                    (59, "1"),
                ],
            ),
            entry(
                4,
                4_000,
                rx,
                "8",
                &[
                    (37, "O1"),
                    (11, "C2"),
                    (41, "C1"),
                    (39, "5"),
                    (150, "5"),
                    (6, "0"),
                    (58, "replaced"),
                ],
            ),
            entry(
                5,
                5_000,
                rx,
                "8",
                &[
                    (37, "O1"),
                    (11, "C2"),
                    (39, "1"),
                    (150, "F"),
                    (6, "10.05"),
                    (31, "10.05"),
                    (32, "40"),
                    (14, "40"),
                    (151, "60"),
                ],
            ),
        ]);
        assert_eq!(orders.len(), 1);
        let o = &orders[0];
        assert_eq!(o.root_cl_ord_id, "C1");
        assert_eq!(o.latest_cl_ord_id, "C2");
        assert_eq!(o.order_id, "O1");
        assert_eq!(o.orig_cl_ord_id, "C1");
        assert_eq!(o.account, "ACC1");
        assert_eq!(o.tif, "1");
        assert_eq!(o.ord_status, "1");
        assert_eq!(o.exec_type, "F");
        assert_eq!(o.avg_px, "10.05");
        assert_eq!(o.last_px, "10.05");
        assert_eq!(o.text, "");
        assert_eq!(o.first_time, UtcMillis(1_000));
        assert_eq!(o.last_time, UtcMillis(5_000));
        assert_eq!(o.price, "10.05");
        assert_eq!((o.cum_qty.as_str(), o.leaves_qty.as_str()), ("40", "60"));
        assert_eq!(o.pending_request, None);
    }

    /// A row click and a send show the order's chain, so a reject of one of its messages must
    /// show there too.
    #[test]
    fn session_and_business_rejects_of_an_order_message_join_its_chain() {
        let (tx, rx) = (Direction::Sent, Direction::Received);
        let order = |id, cl: &str| {
            entry(
                id,
                1,
                tx,
                "D",
                &[
                    (11, cl),
                    (55, "X"),
                    (54, "1"),
                    (38, "5"),
                    (40, "2"),
                    (44, "1"),
                ],
            )
        };
        let orders = blotter(vec![
            order(2, "C1"),
            order(3, "C2"),
            entry(4, 2, rx, "3", &[(45, "2"), (371, "44")]),
            entry(5, 3, rx, "j", &[(379, "C2"), (380, "0")]),
            entry(6, 4, rx, "3", &[(45, "99")]),
        ]);
        let chain = |cl: &str| {
            orders
                .iter()
                .find(|o| o.root_cl_ord_id == cl)
                .unwrap()
                .chain_entry_ids
                .clone()
        };
        assert_eq!(chain("C1"), [2, 4]);
        assert_eq!(chain("C2"), [3, 5]);
    }

    /// Text (58) and LastPx (31) show the latest message of the chain, and stay empty when
    /// that message has none: an old reject reason or fill price does not linger.
    #[test]
    fn text_and_last_px_come_from_the_latest_message_of_the_chain() {
        let (tx, rx) = (Direction::Sent, Direction::Received);
        let new = entry(
            1,
            1,
            tx,
            "D",
            &[
                (11, "C1"),
                (55, "X"),
                (54, "1"),
                (38, "9"),
                (40, "2"),
                (44, "1"),
            ],
        );
        let fill = entry(
            2,
            2,
            rx,
            "8",
            &[(11, "C1"), (39, "1"), (150, "F"), (31, "1.5"), (58, "part")],
        );
        let ack = entry(3, 3, rx, "8", &[(11, "C1"), (39, "1"), (150, "0")]);
        let cancel = entry(
            4,
            4,
            tx,
            "F",
            &[(11, "C2"), (41, "C1"), (55, "X"), (58, "operator")],
        );
        let latest = |rows: Vec<Entry>| {
            let order = blotter(rows).remove(0);
            (order.text, order.last_px)
        };
        assert_eq!(
            latest(vec![new.clone(), fill.clone()]),
            ("part".into(), "1.5".into())
        );
        assert_eq!(
            latest(vec![new.clone(), fill.clone(), ack.clone()]),
            (String::new(), String::new())
        );
        assert_eq!(
            latest(vec![new, fill, ack, cancel]),
            ("operator".into(), String::new())
        );
    }

    #[test]
    fn a_sent_request_is_pending_until_its_report_or_reject() {
        let (tx, rx) = (Direction::Sent, Direction::Received);
        let new = entry(
            1,
            1,
            tx,
            "D",
            &[
                (11, "C1"),
                (55, "X"),
                (54, "1"),
                (38, "5"),
                (40, "2"),
                (44, "1"),
            ],
        );
        let ack = entry(2, 2, rx, "8", &[(11, "C1"), (39, "0"), (150, "0")]);
        let cancel = entry(3, 3, tx, "F", &[(11, "C2"), (41, "C1"), (55, "X")]);
        let fill = entry(4, 4, rx, "8", &[(11, "C1"), (39, "1"), (150, "F")]);
        let reject = entry(5, 5, rx, "9", &[(11, "C2"), (41, "C1"), (39, "1")]);
        let orders = blotter(vec![new.clone(), ack.clone()]);
        assert_eq!(orders[0].ord_status, "0");
        assert_eq!(orders[0].pending_request, None);
        let orders = blotter(vec![new.clone(), ack.clone(), cancel.clone(), fill.clone()]);
        assert_eq!(orders[0].pending_request.as_deref(), Some("C2"));
        let orders = blotter(vec![new, ack, cancel, fill, reject]);
        assert_eq!(orders[0].pending_request, None);
        assert_eq!(orders[0].ord_status, "1");
    }

    #[test]
    fn blotter_tracks_replace_cancel_trade_targets_and_reverts_rejected_replace() {
        let (tx, rx) = (Direction::Sent, Direction::Received);
        let new = entry(
            1,
            1,
            rx,
            "D",
            &[
                (11, "C1"),
                (55, "AAPL"),
                (54, "1"),
                (38, "100"),
                (40, "2"),
                (44, "150.00"),
            ],
        );
        let ack = entry(
            2,
            2,
            tx,
            "8",
            &[(37, "O1"), (17, "E1"), (11, "C1"), (150, "0"), (39, "0")],
        );
        let rpl_bad = entry(
            3,
            3,
            rx,
            "G",
            &[
                (11, "C2"),
                (41, "C1"),
                (55, "AAPL"),
                (54, "1"),
                (38, "200"),
                (40, "2"),
                (44, "199.00"),
            ],
        );
        let pending = blotter(vec![new.clone(), ack.clone(), rpl_bad.clone()]);
        assert_eq!(pending[0].working_order_entry_id, 1);
        assert_eq!(pending[0].latest_replace_entry_id, Some(3));
        assert_eq!(pending[0].pending_incoming_kind.as_deref(), Some("G"));
        assert_eq!(pending[0].target_entry_for(Action::Replace), 3);
        assert_eq!(pending[0].target_entry_for(Action::FullFill), 1);

        let rej_rpl = entry(
            4,
            4,
            tx,
            "9",
            &[(37, "O1"), (11, "C2"), (41, "C1"), (39, "0"), (434, "2")],
        );
        let reverted = blotter(vec![
            new.clone(),
            ack.clone(),
            rpl_bad.clone(),
            rej_rpl.clone(),
        ]);
        assert_eq!(reverted[0].latest_cl_ord_id, "C1");
        assert_eq!(reverted[0].price, "150.00");
        assert_eq!(reverted[0].quantity, "100");
        assert_eq!(reverted[0].working_order_entry_id, 1);
        assert_eq!(reverted[0].pending_incoming_kind, None);

        let rpl_ok = entry(
            5,
            5,
            rx,
            "G",
            &[
                (11, "C3"),
                (41, "C1"),
                (55, "AAPL"),
                (54, "1"),
                (38, "120"),
                (40, "2"),
                (44, "155.00"),
            ],
        );
        let rpld = entry(
            6,
            6,
            tx,
            "8",
            &[
                (37, "O1"),
                (17, "E2"),
                (11, "C3"),
                (41, "C1"),
                (150, "5"),
                (39, "0"),
                (38, "120"),
                (44, "155.00"),
            ],
        );
        let fill = entry(
            7,
            7,
            tx,
            "8",
            &[
                (37, "O1"),
                (17, "E3"),
                (11, "C3"),
                (150, "F"),
                (39, "1"),
                (32, "40"),
                (31, "155.00"),
                (14, "40"),
                (151, "80"),
            ],
        );
        let cxl = entry(
            8,
            8,
            rx,
            "F",
            &[(11, "C4"), (41, "C3"), (55, "AAPL"), (54, "1"), (38, "120")],
        );
        let full_chain = blotter(vec![new, ack, rpl_bad, rej_rpl, rpl_ok, rpld, fill, cxl]);
        assert_eq!(full_chain[0].working_order_entry_id, 5);
        assert_eq!(full_chain[0].latest_cancel_entry_id, Some(8));
        assert_eq!(full_chain[0].latest_trade_entry_id, Some(7));
        assert_eq!(full_chain[0].pending_incoming_kind.as_deref(), Some("F"));
        assert_eq!(full_chain[0].target_entry_for(Action::Cancel), 8);
        assert_eq!(full_chain[0].target_entry_for(Action::RejectCancel), 8);
        assert_eq!(full_chain[0].target_entry_for(Action::FullFill), 5);
        assert_eq!(full_chain[0].target_entry_for(Action::Bust), 7);
    }
}
