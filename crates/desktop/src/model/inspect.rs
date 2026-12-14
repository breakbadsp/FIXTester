use std::collections::BTreeMap;

use fix_codec::{Decoder, Fields, GroupDef};
use fix_dict::Version;

use super::{FIELDS_MAX, extract_customer};
use crate::store::{Direction, Entry, escape};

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
    pub latest_entry_id: i64,
    pub symbol: String,
    pub customer: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub price: String,
    pub cum_qty: String,
    pub leaves_qty: String,
    pub status_badge: String,
    pub severity: Severity,
    pub incoming: bool,
    pub multileg: bool,
    pub mleg_asset: Option<String>,
    pub chain_entry_ids: Vec<i64>,
}

pub fn is_heartbeat(row: &Entry) -> bool {
    row.kind == "0"
}

pub fn entry_severity(row: &Entry) -> Severity {
    if matches!(row.kind.as_str(), "3" | "j" | "9") {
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
    if row.kind == "8" {
        let mut decoder = Decoder::new(FIELDS_MAX);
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

pub fn entry_badge(row: &Entry) -> Option<(&'static str, Severity)> {
    if row.status == "Automation skipped" {
        return Some(("AUTO SKIP", Severity::Warning));
    }
    if !matches!(row.status.as_str(), "Sent" | "Received") && !row.status.is_empty() {
        return Some(("FAULT", entry_severity(row)));
    }
    match row.kind.as_str() {
        "3" => Some(("SESS REJ", Severity::Error)),
        "j" => Some(("BIZ REJ", Severity::Error)),
        "9" => Some(("CXL REJ", Severity::Error)),
        "2" => Some(("RESEND", Severity::Warning)),
        "4" => Some(("SEQ RST", Severity::Warning)),
        "8" => exec_report_badge(row),
        _ => None,
    }
}

fn exec_report_badge(row: &Entry) -> Option<(&'static str, Severity)> {
    let mut decoder = Decoder::new(FIELDS_MAX);
    let msg = decoder.decode(&row.raw).ok()?;
    let fields = msg.fields();
    match fields.get(150) {
        Some(b"H") => return Some(("BUST", Severity::Warning)),
        Some(b"G") => return Some(("CORRECT", Severity::Warning)),
        Some(b"8") => return Some(("REJECTED", Severity::Error)),
        _ => {}
    }
    match fields.get(39) {
        Some(b"0") => Some(("NEW", Severity::Success)),
        Some(b"1") => Some(("PARTIAL", Severity::Success)),
        Some(b"2") => Some(("FILLED", Severity::Success)),
        Some(b"3") => Some(("DONE", Severity::Normal)),
        Some(b"4") => Some(("CANCELED", Severity::Warning)),
        Some(b"5") => Some(("REPLACED", Severity::Success)),
        Some(b"6") => Some(("PND CXL", Severity::Warning)),
        Some(b"8") => Some(("REJECTED", Severity::Error)),
        Some(b"A") => Some(("PND NEW", Severity::Warning)),
        Some(b"C") => Some(("EXPIRED", Severity::Warning)),
        Some(b"E") => Some(("PND RPL", Severity::Warning)),
        _ => None,
    }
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

pub fn diagnose(version: Version, row: &Entry) -> Option<Diagnosis> {
    let severity = entry_severity(row);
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
    let mut decoder = Decoder::new(FIELDS_MAX);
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
    let dict = version.dictionary();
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
            enum_label(version, tag, raw)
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
    version: Version,
    raw: &[u8],
    highlight_tag: Option<u32>,
) -> Option<Vec<FieldNode>> {
    let mut decoder = Decoder::new(FIELDS_MAX);
    let msg = decoder.decode(raw).ok()?;
    let dict = version.dictionary();
    let kind = std::str::from_utf8(msg.msg_type()).unwrap_or_default();
    let def = dict.message(kind);
    let mut cursor = msg.fields();
    let mut nodes = Vec::new();
    while let Some((tag, val)) = cursor.iter().next() {
        if let Some(group_def) = def.and_then(|m| m.body.group(tag))
            && let Some((node, consumed)) = decode_group(version, cursor, group_def, highlight_tag)
        {
            nodes.push(node);
            cursor = cursor.skip(consumed);
            continue;
        }
        nodes.push(scalar_node(version, tag, val, highlight_tag));
        cursor = cursor.skip(1);
    }
    Some(nodes)
}

fn decode_group(
    version: Version,
    fields: Fields<'_>,
    def: &GroupDef<'_>,
    highlight_tag: Option<u32>,
) -> Option<(FieldNode, usize)> {
    let group = fields.group(def).ok()??;
    let dict = version.dictionary();
    let count = fields.iter().next().map_or_default(|(_, raw)| escape(raw));
    let mut entries = Vec::new();
    let mut consumed = 1;
    for entry in group.entries() {
        consumed += entry.len();
        let mut children = Vec::new();
        for (tag, val) in entry.iter() {
            children.push(scalar_node(version, tag, val, highlight_tag));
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

fn scalar_node(version: Version, tag: u32, raw: &[u8], highlight_tag: Option<u32>) -> FieldNode {
    let dict = version.dictionary();
    FieldNode::Scalar {
        tag,
        name: dict.field(tag).map_or("Custom", |f| f.name),
        value: enum_label(version, tag, raw),
        highlight: highlight_tag == Some(tag),
    }
}

pub fn enum_label(version: Version, tag: u32, value: &[u8]) -> String {
    let raw = escape(value);
    let name = version.dictionary().field(tag).and_then(|def| {
        def.values
            .iter()
            .find(|item| item.value.as_bytes() == value)
    });
    name.map_or_else(|| raw.clone(), |item| format!("{raw}  {}", item.name))
}

pub fn diff_against_chain(version: Version, row: &Entry, entries: &[Entry]) -> Option<MessageDiff> {
    let mut decoder = Decoder::new(FIELDS_MAX);
    let current = decoder.decode(&row.raw).ok()?;
    let fields = current.fields();
    let ref_seq = fields.get(45).and_then(|v| std::str::from_utf8(v).ok());
    let orig_id = fields.get(41).and_then(|v| std::str::from_utf8(v).ok());
    let cl_id = fields.get(11).and_then(|v| std::str::from_utf8(v).ok());

    let base = find_base_entry(row, entries, ref_seq, orig_id, cl_id)?;
    let mut base_dec = Decoder::new(FIELDS_MAX);
    let base_msg = base_dec.decode(&base.raw).ok()?;
    let rows = build_diff_rows(version, base_msg.fields(), fields);
    let base_name = version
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
    row: &Entry,
    entries: &'a [Entry],
    ref_seq: Option<&str>,
    orig_id: Option<&str>,
    cl_id: Option<&str>,
) -> Option<&'a Entry> {
    let mut decoder = Decoder::new(FIELDS_MAX);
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

fn build_diff_rows(version: Version, left: Fields<'_>, right: Fields<'_>) -> Vec<DiffRow> {
    let dict = version.dictionary();
    let skip = |tag: u32| matches!(tag, 8 | 9 | 10 | 34 | 49 | 52 | 56 | 60);
    let mut left_map: BTreeMap<u32, String> = BTreeMap::new();
    for (tag, val) in left.iter() {
        if !skip(tag) {
            left_map
                .entry(tag)
                .or_insert_with(|| enum_label(version, tag, val));
        }
    }
    let mut right_map: BTreeMap<u32, String> = BTreeMap::new();
    for (tag, val) in right.iter() {
        if !skip(tag) {
            right_map
                .entry(tag)
                .or_insert_with(|| enum_label(version, tag, val));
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

pub fn build_blotter(version: Version, entries: &[Entry]) -> Vec<BlotterOrder> {
    let mut chains: Vec<BlotterOrder> = Vec::new();
    let mut id_to_chain: BTreeMap<String, usize> = BTreeMap::new();
    let mut decoder = Decoder::new(FIELDS_MAX);

    for row in entries.iter().rev() {
        if !matches!(row.kind.as_str(), "D" | "AB" | "G" | "AC" | "F" | "8" | "9") {
            continue;
        }
        let Ok(msg) = decoder.decode(&row.raw) else {
            continue;
        };
        let fields = msg.fields();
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
            chains.push(new_blotter_order(version, row, msg, &cl_id, str_val));
            id_to_chain.insert(cl_id, idx);
        } else if let Some(idx) = existing {
            apply_chain_update(
                &mut chains[idx],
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

fn new_blotter_order(
    version: Version,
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
    let badge = if row.status == "Automation skipped" {
        "AUTO SKIP"
    } else if row.direction == Direction::Received {
        "INCOMING"
    } else {
        "SENT"
    };
    let multileg = row.kind == "AB";
    let mleg_asset = multileg.then(|| {
        super::multileg::MultilegTicket::from_sent(
            super::multileg::MultilegAction::New,
            version,
            msg,
        )
        .map_or_else(|_| "options".to_owned(), |t| t.asset_class.key().to_owned())
    });
    BlotterOrder {
        root_cl_ord_id: cl_id.to_owned(),
        latest_cl_ord_id: cl_id.to_owned(),
        latest_order_entry_id: row.id,
        latest_entry_id: row.id,
        symbol: str_val(55),
        customer: extract_customer(version, msg),
        side: str_val(54),
        order_type: ord_type,
        quantity: qty.clone(),
        price,
        cum_qty: "0".into(),
        leaves_qty: qty,
        status_badge: badge.into(),
        severity: entry_severity(row),
        incoming: row.direction == Direction::Received,
        multileg,
        mleg_asset,
        chain_entry_ids: vec![row.id],
    }
}

fn apply_chain_update(
    order: &mut BlotterOrder,
    id_to_chain: &mut BTreeMap<String, usize>,
    idx: usize,
    row: &Entry,
    cl_id: &str,
    str_val: impl Fn(u32) -> String,
) {
    order.latest_entry_id = row.id;
    order.chain_entry_ids.push(row.id);
    if !cl_id.is_empty() {
        id_to_chain.insert(cl_id.to_owned(), idx);
        if matches!(row.kind.as_str(), "G" | "AC") {
            cl_id.clone_into(&mut order.latest_cl_ord_id);
            order.latest_order_entry_id = row.id;
        }
    }
    if matches!(row.kind.as_str(), "G" | "AC") {
        let qty = str_val(38);
        if !qty.is_empty() {
            order.quantity = qty;
        }
        let px = str_val(44);
        if !px.is_empty() {
            order.price = px;
        }
    }
    if row.kind == "8" {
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
    }
    if let Some((badge, sev)) = entry_badge(row) {
        order.status_badge = badge.into();
        order.severity = sev;
    }
}
