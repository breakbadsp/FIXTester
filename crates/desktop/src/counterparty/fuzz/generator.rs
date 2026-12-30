//! Seeded deterministic random FIX fuzzer (`SplitMix64`).
//!
//! Each generated case derives an independent PRNG stream from `(seed, case_idx)`, so single-case
//! replay produces identical wire payloads regardless of earlier cases.

use super::corpus::{self, RANDOM_TAG_POOL, ValueKind};
use super::{Category, FuzzStrategy, Options, TestCase, WireMode};
use crate::counterparty::session_faults::Side;
use std::fmt::Write as _;

const CLIENT_MSG_TYPES: &[&str] = &["D", "G", "F", "H", "AB", "E", "q"];
const VENUE_MSG_TYPES: &[&str] = &["8", "9"];
const UNKNOWN_MSG_TYPES: &[&str] = &["ZZ", "99", "QX", "BAD", "?", "AA", "XX"];
const RAW_MALFORMED_FRAGMENTS: &[&str] = &[
    "ABC=1",
    "=VAL",
    "55",
    "-1=NEG",
    "0=ZERO",
    "999999999999=BIG",
    "11=A=B=C",
    "=",
];
const ALL_VALUE_KINDS: &[ValueKind] = &[
    ValueKind::Qty,
    ValueKind::Price,
    ValueKind::Int,
    ValueKind::Enum,
    ValueKind::Date,
    ValueKind::Timestamp,
    ValueKind::Identifier,
    ValueKind::Text,
];
const SAMPLE_TRANSACT_TIME: &str = "20260115-14:30:00.000";

/// Zero-dependency deterministic `SplitMix64` PRNG.
#[derive(Debug, Clone)]
struct Rng {
    state: u64,
}

impl Rng {
    const fn mix(mut z: u64) -> u64 {
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn for_case(seed: u64, case_idx: usize) -> Self {
        let idx = u64::try_from(case_idx).unwrap_or(u64::MAX);
        let mixed = Self::mix(seed ^ idx.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        Self { state: mixed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        Self::mix(self.state)
    }

    fn range(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        let bound = u64::try_from(n).unwrap_or(u64::MAX);
        usize::try_from(self.next_u64() % bound).unwrap_or(0)
    }

    fn range_inclusive(&mut self, low: usize, high: usize) -> usize {
        if high <= low {
            return low;
        }
        low + self.range(high - low + 1)
    }

    fn chance(&mut self, num: u32, den: u32) -> bool {
        if den == 0 || num == 0 {
            return false;
        }
        if num >= den {
            return true;
        }
        (self.next_u64() % u64::from(den)) < u64::from(num)
    }

    fn pick<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        if slice.is_empty() {
            return None;
        }
        slice.get(self.range(slice.len()))
    }

    fn pick_or<'a, T>(&mut self, slice: &'a [T], fallback: &'a T) -> &'a T {
        self.pick(slice).unwrap_or(fallback)
    }

    fn ascii_string(&mut self, len: usize) -> String {
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            let byte = u8::try_from(0x20 + self.range(0x5F)).unwrap_or(b'A');
            out.push(char::from(byte));
        }
        out
    }

    fn random_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let byte = u8::try_from(self.next_u64() & 0xFF).unwrap_or(0xFF);
            out.push(byte);
        }
        out
    }
}

/// Generates `options.random_count` deterministic random fuzz cases.
pub(super) fn generate_random_cases(options: &Options, start_index: usize) -> Vec<TestCase> {
    let mut cases = Vec::with_capacity(options.random_count);
    for case_idx in 0..options.random_count {
        let strategy = select_strategy(options, case_idx);
        let index = start_index + case_idx + 1;
        cases.push(build_one_case(options, strategy, case_idx, index));
    }
    cases
}

fn select_strategy(options: &Options, case_idx: usize) -> FuzzStrategy {
    if options.strategies.is_empty() {
        return FuzzStrategy::TemplateMutate;
    }
    options
        .strategies
        .get(case_idx % options.strategies.len())
        .copied()
        .unwrap_or(FuzzStrategy::TemplateMutate)
}

fn build_one_case(
    options: &Options,
    strategy: FuzzStrategy,
    case_idx: usize,
    index: usize,
) -> TestCase {
    let mut rng = Rng::for_case(options.seed, case_idx);
    match strategy {
        FuzzStrategy::TemplateMutate => gen_template_mutate(&mut rng, options, case_idx, index),
        FuzzStrategy::TagSoup => gen_tag_soup(&mut rng, options, case_idx, index),
        FuzzStrategy::GroupChaos => gen_group_chaos(&mut rng, options, case_idx, index),
        FuzzStrategy::WireCorrupt => gen_wire_corrupt(&mut rng, options, case_idx, index),
    }
}

fn default_msg_types(side: Side) -> &'static [&'static str] {
    match side {
        Side::Client => CLIENT_MSG_TYPES,
        Side::Venue => VENUE_MSG_TYPES,
    }
}

fn pick_msg_type(rng: &mut Rng, options: &Options, allow_unknown: bool) -> String {
    let defaults = default_msg_types(options.side);
    if !options.msg_types.is_empty() {
        let filtered: Vec<&str> = defaults
            .iter()
            .copied()
            .filter(|m| options.msg_types.iter().any(|allowed| allowed == m))
            .collect();
        if let Some(chosen) = rng.pick(&filtered) {
            return (*chosen).to_owned();
        }
        if let Some(chosen) = rng.pick(&options.msg_types) {
            return chosen.clone();
        }
    }
    if allow_unknown && rng.chance(1, 5) {
        return (*rng.pick_or(UNKNOWN_MSG_TYPES, &"ZZ")).to_owned();
    }
    let fallback = match options.side {
        Side::Client => "D",
        Side::Venue => "8",
    };
    (*rng.pick_or(defaults, &fallback)).to_owned()
}

fn base_template(options: &Options, msg_type: &str, case_num: usize) -> Vec<(u32, String)> {
    match options.side {
        Side::Client => client_template(options, msg_type, case_num),
        Side::Venue => venue_template(options, msg_type, case_num),
    }
}

fn push_account(fields: &mut Vec<(u32, String)>, options: &Options) {
    if !options.account.is_empty() {
        fields.push((1, options.account.clone()));
    }
}

fn client_template(options: &Options, msg_type: &str, case_num: usize) -> Vec<(u32, String)> {
    let cl_ord_id = format!("FZ{case_num:04}");
    let orig_id = format!("ORIG{case_num:04}");
    let sym = options.symbol.clone();
    let mut fields = Vec::with_capacity(14);
    match msg_type {
        "G" => {
            fields.push((11, cl_ord_id));
            fields.push((41, orig_id));
            push_account(&mut fields, options);
            fields.extend([
                (21, "1".into()),
                (55, sym),
                (54, "1".into()),
                (60, SAMPLE_TRANSACT_TIME.into()),
                (38, "150".into()),
                (40, "2".into()),
                (44, "151.00".into()),
            ]);
        }
        "F" => {
            fields.push((11, cl_ord_id));
            fields.push((41, orig_id));
            push_account(&mut fields, options);
            fields.extend([
                (55, sym),
                (54, "1".into()),
                (60, SAMPLE_TRANSACT_TIME.into()),
                (38, "100".into()),
            ]);
        }
        "H" => {
            fields.push((11, cl_ord_id));
            push_account(&mut fields, options);
            fields.extend([(55, sym), (54, "1".into())]);
        }
        "AB" => {
            client_multileg_template(&mut fields, options, cl_ord_id, &sym);
        }
        "E" => {
            client_list_template(&mut fields, options, case_num, cl_ord_id, sym);
        }
        "q" => {
            fields.extend([
                (11, cl_ord_id),
                (530, "7".into()),
                (55, sym),
                (60, SAMPLE_TRANSACT_TIME.into()),
            ]);
        }
        _ => client_nos_template(&mut fields, options, cl_ord_id, sym),
    }
    fields
}

fn client_nos_template(
    fields: &mut Vec<(u32, String)>,
    options: &Options,
    cl_ord_id: String,
    sym: String,
) {
    fields.push((11, cl_ord_id));
    push_account(fields, options);
    fields.extend([
        (21, "1".into()),
        (55, sym),
        (54, "1".into()),
        (60, SAMPLE_TRANSACT_TIME.into()),
        (38, "100".into()),
        (40, "2".into()),
        (44, "150.25".into()),
        (59, "0".into()),
    ]);
}

fn client_multileg_template(
    fields: &mut Vec<(u32, String)>,
    options: &Options,
    cl_ord_id: String,
    sym: &str,
) {
    fields.push((11, cl_ord_id));
    push_account(fields, options);
    fields.extend([
        (55, sym.to_owned()),
        (54, "1".into()),
        (60, SAMPLE_TRANSACT_TIME.into()),
        (38, "10".into()),
        (40, "2".into()),
        (44, "5.50".into()),
        (555, "2".into()),
        (600, format!("{sym}_L1")),
        (623, "1".into()),
        (624, "1".into()),
        (600, format!("{sym}_L2")),
        (623, "1".into()),
        (624, "2".into()),
    ]);
}

fn client_list_template(
    fields: &mut Vec<(u32, String)>,
    options: &Options,
    case_num: usize,
    cl_ord_id: String,
    sym: String,
) {
    fields.extend([
        (66, format!("LIST{case_num:04}")),
        (394, "1".into()),
        (68, "1".into()),
        (73, "1".into()),
        (11, cl_ord_id),
        (67, "1".into()),
    ]);
    push_account(fields, options);
    fields.extend([
        (55, sym),
        (54, "1".into()),
        (38, "100".into()),
        (40, "2".into()),
        (44, "150.25".into()),
    ]);
}

fn venue_template(options: &Options, msg_type: &str, case_num: usize) -> Vec<(u32, String)> {
    let cl_ord_id = format!("FZ{case_num:04}");
    let order_id = format!("ORD{case_num:04}");
    let mut fields = Vec::with_capacity(14);
    if msg_type == "9" {
        fields.extend([
            (37, order_id),
            (11, cl_ord_id),
            (41, format!("ORIG{case_num:04}")),
            (39, "8".into()),
            (434, "1".into()),
            (102, "1".into()),
            (58, "Unable to cancel".into()),
        ]);
        return fields;
    }
    fields.extend([
        (37, order_id),
        (11, cl_ord_id),
        (17, format!("EXEC{case_num:04}")),
        (150, "0".into()),
        (39, "0".into()),
    ]);
    push_account(&mut fields, options);
    fields.extend([
        (55, options.symbol.clone()),
        (54, "1".into()),
        (38, "100".into()),
        (40, "2".into()),
        (44, "150.25".into()),
        (151, "100".into()),
        (14, "0".into()),
        (6, "0".into()),
        (60, SAMPLE_TRANSACT_TIME.into()),
    ]);
    fields
}

fn pick_random_tag(rng: &mut Rng, options: &Options) -> u32 {
    if !options.custom_tags.is_empty()
        && rng.chance(3, 10)
        && let Some(&tag) = rng.pick(&options.custom_tags)
    {
        return tag;
    }
    if rng.chance(1, 4) {
        let high = rng.range_inclusive(5_000, 99_999);
        return u32::try_from(high).unwrap_or(5_000);
    }
    rng.pick(RANDOM_TAG_POOL).map_or(58, |&(tag, _)| tag)
}

fn hostile_value_for(
    rng: &mut Rng,
    tag: u32,
    options: &Options,
    allow_long: bool,
) -> (String, String) {
    if !options.custom_values.is_empty()
        && rng.chance(1, 6)
        && let Some(custom) = rng.pick(&options.custom_values)
    {
        let summary = format!("custom({})", summarize_val(custom));
        return (custom.clone(), summary);
    }
    if allow_long && rng.chance(1, 7) {
        let len = rng.range_inclusive(256, 2_048);
        return (corpus::long_string("FUZZ_", len), format!("long({len}B)"));
    }
    let kind = if rng.chance(3, 4) {
        corpus::kind_for_tag(tag)
    } else {
        *rng.pick_or(ALL_VALUE_KINDS, &ValueKind::Text)
    };
    let bank = corpus::bank_for(kind);
    let &(label, val) = rng.pick_or(bank, &("empty", ""));
    (val.to_owned(), label.to_owned())
}

fn summarize_val(val: &str) -> String {
    if val.is_empty() {
        return "<empty>".into();
    }
    let mut out = String::new();
    for ch in val.chars().take(16) {
        if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    if val.chars().count() > 16 {
        out.push_str("...");
    }
    out
}

fn gen_template_mutate(
    rng: &mut Rng,
    options: &Options,
    case_idx: usize,
    index: usize,
) -> TestCase {
    let case_num = case_idx + 1;
    let msg_type = pick_msg_type(rng, options, false);
    let mut fields = base_template(options, &msg_type, case_num);
    let mut raw_fragments = Vec::new();
    let mutation_count = rng.range_inclusive(1, 4);
    let mut notes = Vec::with_capacity(mutation_count);

    for _ in 0..mutation_count {
        apply_template_mutation(rng, options, &mut fields, &mut raw_fragments, &mut notes);
    }

    let strategy = FuzzStrategy::TemplateMutate;
    let suffix = if mutation_count == 1 {
        "mutation"
    } else {
        "mutations"
    };
    let disruptive = !raw_fragments.is_empty();
    TestCase {
        id: format!("fuzz_{case_num:04}"),
        index,
        category: Category::RandomFuzz,
        title: format!(
            "Random [{}] 35={msg_type} · {mutation_count} {suffix}",
            strategy.title()
        ),
        detail: format!("Mutated 35={msg_type} template: {}", notes.join("; ")),
        msg_type: msg_type.clone(),
        disruptive,
        flag_if_accepted: true,
        random_case: Some(case_num),
        wire: WireMode::Framed {
            msg_type,
            fields,
            header_overrides: Vec::new(),
            raw_fragments,
            advance_seq: true,
        },
    }
}

fn apply_template_mutation(
    rng: &mut Rng,
    options: &Options,
    fields: &mut Vec<(u32, String)>,
    raw_fragments: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    if options.allow_disruptive && rng.chance(1, 8) {
        let frag = *rng.pick_or(RAW_MALFORMED_FRAGMENTS, &"ABC=1");
        raw_fragments.push(frag.to_owned());
        notes.push(format!("raw '{frag}'"));
        return;
    }
    let roll = rng.range(100);
    if roll < 45 && !fields.is_empty() {
        let pos = rng.range(fields.len());
        let tag = fields[pos].0;
        let (val, label) = hostile_value_for(rng, tag, options, true);
        fields[pos].1 = val;
        notes.push(format!("{tag}={label}"));
    } else if roll < 65 && fields.len() > 1 {
        let pos = rng.range(fields.len());
        let (tag, _) = fields.remove(pos);
        notes.push(format!("drop {tag}"));
    } else if roll < 80 && !fields.is_empty() {
        let pos = rng.range(fields.len());
        let tag = fields[pos].0;
        let (val, label) = hostile_value_for(rng, tag, options, false);
        let insert_at = rng.range(fields.len() + 1);
        fields.insert(insert_at, (tag, val));
        notes.push(format!("dup {tag}={label}"));
    } else {
        let tag = pick_random_tag(rng, options);
        let (val, label) = hostile_value_for(rng, tag, options, true);
        let insert_at = rng.range(fields.len() + 1);
        fields.insert(insert_at, (tag, val));
        notes.push(format!("inject {tag}={label}"));
    }
}

fn gen_tag_soup(rng: &mut Rng, options: &Options, case_idx: usize, index: usize) -> TestCase {
    let case_num = case_idx + 1;
    let msg_type = pick_msg_type(rng, options, true);
    let target_tags = rng.range_inclusive(3, 22);
    let mut fields = Vec::with_capacity(target_tags + 4);
    let mut dup_count = 0usize;
    let mut sample_notes = Vec::new();

    for _ in 0..target_tags {
        let tag = pick_random_tag(rng, options);
        let (val, label) = tag_soup_value(rng, tag, options);
        if sample_notes.len() < 4 {
            sample_notes.push(format!("{tag}={label}"));
        }
        fields.push((tag, val));
        if rng.chance(1, 6) {
            let (dup_val, _) = hostile_value_for(rng, tag, options, false);
            fields.push((tag, dup_val));
            dup_count += 1;
        }
    }

    let strategy = FuzzStrategy::TagSoup;
    let total = fields.len();
    let detail = format!(
        "Tag soup on 35={msg_type}: {total} fields ({dup_count} duplicates); sample: {}",
        sample_notes.join(", ")
    );
    TestCase {
        id: format!("fuzz_{case_num:04}"),
        index,
        category: Category::RandomFuzz,
        title: format!("Random [{}] 35={msg_type} · {total} tags", strategy.title()),
        detail,
        msg_type: msg_type.clone(),
        disruptive: false,
        flag_if_accepted: true,
        random_case: Some(case_num),
        wire: WireMode::Framed {
            msg_type,
            fields,
            header_overrides: Vec::new(),
            raw_fragments: Vec::new(),
            advance_seq: true,
        },
    }
}

fn tag_soup_value(rng: &mut Rng, tag: u32, options: &Options) -> (String, String) {
    if !options.custom_values.is_empty()
        && rng.chance(1, 5)
        && let Some(custom) = rng.pick(&options.custom_values)
    {
        return (custom.clone(), format!("custom({})", summarize_val(custom)));
    }
    if rng.chance(1, 3) {
        let len = rng.range(64);
        let text = rng.ascii_string(len);
        let label = format!("ascii({len}B)");
        return (text, label);
    }
    let cross = rng.chance(1, 5);
    hostile_value_for(rng, tag, options, cross)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupKind {
    Parties,
    Legs,
    SecurityAltId,
    Allocs,
    ContraBrokers,
}

impl GroupKind {
    const fn count_tag(self) -> u32 {
        match self {
            Self::Parties => 453,
            Self::Legs => 555,
            Self::SecurityAltId => 454,
            Self::Allocs => 78,
            Self::ContraBrokers => 382,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Parties => "453(Parties)",
            Self::Legs => "555(Legs)",
            Self::SecurityAltId => "454(SecAltID)",
            Self::Allocs => "78(Allocs)",
            Self::ContraBrokers => "382(ContraBrokers)",
        }
    }
}

const CLIENT_GROUPS: &[GroupKind] = &[
    GroupKind::Parties,
    GroupKind::Legs,
    GroupKind::SecurityAltId,
    GroupKind::Allocs,
];
const VENUE_GROUPS: &[GroupKind] = &[
    GroupKind::Parties,
    GroupKind::Legs,
    GroupKind::SecurityAltId,
    GroupKind::Allocs,
    GroupKind::ContraBrokers,
];

fn gen_group_chaos(rng: &mut Rng, options: &Options, case_idx: usize, index: usize) -> TestCase {
    let case_num = case_idx + 1;
    let msg_type = pick_msg_type(rng, options, false);
    let mut fields = base_template(options, &msg_type, case_num);
    let pool = match options.side {
        Side::Client => CLIENT_GROUPS,
        Side::Venue => VENUE_GROUPS,
    };
    let group_count = rng.range_inclusive(1, 2);
    let mut group_labels = Vec::with_capacity(group_count);
    let mut notes = Vec::with_capacity(group_count);

    for _ in 0..group_count {
        let kind = *rng.pick_or(pool, &GroupKind::Parties);
        let (group_fields, note) = build_corrupted_group(rng, kind, options);
        group_labels.push(kind.label());
        notes.push(note);
        fields.extend(group_fields);
    }

    let strategy = FuzzStrategy::GroupChaos;
    TestCase {
        id: format!("fuzz_{case_num:04}"),
        index,
        category: Category::RandomFuzz,
        title: format!(
            "Random [{}] 35={msg_type} · {}",
            strategy.title(),
            group_labels.join(" + ")
        ),
        detail: format!("Corrupted groups on 35={msg_type}: {}", notes.join("; ")),
        msg_type: msg_type.clone(),
        disruptive: false,
        flag_if_accepted: true,
        random_case: Some(case_num),
        wire: WireMode::Framed {
            msg_type,
            fields,
            header_overrides: Vec::new(),
            raw_fragments: Vec::new(),
            advance_seq: true,
        },
    }
}

fn build_corrupted_group(
    rng: &mut Rng,
    kind: GroupKind,
    options: &Options,
) -> (Vec<(u32, String)>, String) {
    let real_count = rng.range_inclusive(1, 3);
    let mut entries = group_entries(rng, kind, real_count, options);
    let mut declared = real_count.to_string();
    let mut faults = Vec::new();
    let first = rng.range(4);
    let mut modes = vec![first];
    if rng.chance(1, 2) {
        modes.push((first + 1 + rng.range(3)) % 4);
    }

    for mode in modes {
        match mode {
            0 => {
                declared = mismatched_group_count(rng, real_count);
                faults.push(format!("count={declared} (actual {real_count})"));
            }
            1 => {
                drop_group_delimiter(rng, &mut entries);
                faults.push("dropped delimiter".into());
            }
            2 => {
                shuffle_group_entry(rng, &mut entries);
                faults.push("shuffled entry tags".into());
            }
            _ => {
                duplicate_group_tag(rng, &mut entries, options);
                faults.push("duplicate tag in entry".into());
            }
        }
    }

    let mut out = Vec::new();
    out.push((kind.count_tag(), declared));
    for entry in entries {
        out.extend(entry);
    }
    let note = format!("{} [{}]", kind.label(), faults.join(", "));
    (out, note)
}

fn group_entries(
    rng: &mut Rng,
    kind: GroupKind,
    count: usize,
    options: &Options,
) -> Vec<Vec<(u32, String)>> {
    let mut entries = Vec::with_capacity(count);
    for idx in 1..=count {
        let mut entry = match kind {
            GroupKind::Parties => {
                let mut e = vec![
                    (448, format!("PARTY{idx}")),
                    (447, "D".into()),
                    (452, "1".into()),
                ];
                if rng.chance(1, 2) {
                    let sub_count = mismatched_group_count(rng, 1);
                    e.push((802, sub_count));
                    if !rng.chance(1, 3) {
                        e.push((523, format!("SUB{idx}")));
                    }
                    e.push((803, "1".into()));
                }
                e
            }
            GroupKind::Legs => vec![
                (600, format!("{}_L{idx}", options.symbol)),
                (623, "1".into()),
                (624, if idx.is_multiple_of(2) { "2" } else { "1" }.into()),
            ],
            GroupKind::SecurityAltId => {
                vec![(455, format!("ALT{idx:04}")), (456, "4".into())]
            }
            GroupKind::Allocs => {
                vec![(79, format!("ALLOC{idx}")), (80, "50".into())]
            }
            GroupKind::ContraBrokers => vec![
                (375, format!("CB{idx}")),
                (337, format!("TRDR{idx}")),
                (437, "25".into()),
            ],
        };
        if rng.chance(1, 4) && !entry.is_empty() {
            let pos = rng.range(entry.len());
            let tag = entry[pos].0;
            let (val, _) = hostile_value_for(rng, tag, options, false);
            entry[pos].1 = val;
        }
        entries.push(entry);
    }
    entries
}

fn mismatched_group_count(rng: &mut Rng, actual: usize) -> String {
    match rng.range(5) {
        0 => "0".into(),
        1 => "-1".into(),
        2 => (actual + rng.range_inclusive(1, 5)).to_string(),
        3 => "99999".into(),
        _ => "ABC".into(),
    }
}

fn drop_group_delimiter(rng: &mut Rng, entries: &mut [Vec<(u32, String)>]) {
    if entries.is_empty() {
        return;
    }
    let idx = rng.range(entries.len());
    if !entries[idx].is_empty() {
        entries[idx].remove(0);
    }
}

fn shuffle_group_entry(rng: &mut Rng, entries: &mut [Vec<(u32, String)>]) {
    if entries.is_empty() {
        return;
    }
    let idx = rng.range(entries.len());
    let entry = &mut entries[idx];
    if entry.len() >= 2 {
        entry.reverse();
    }
}

fn duplicate_group_tag(rng: &mut Rng, entries: &mut [Vec<(u32, String)>], options: &Options) {
    if entries.is_empty() {
        return;
    }
    let idx = rng.range(entries.len());
    let entry = &mut entries[idx];
    if entry.is_empty() {
        return;
    }
    let pos = rng.range(entry.len());
    let tag = entry[pos].0;
    let (val, _) = hostile_value_for(rng, tag, options, false);
    entry.push((tag, val));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireFault {
    ByteFlipOrUtf8,
    BadBodyLength,
    BadCheckSum,
    SohCorrupt,
    Truncate,
    SplitChunks,
    GarbagePad,
}

const WIRE_FAULTS: &[WireFault] = &[
    WireFault::ByteFlipOrUtf8,
    WireFault::BadBodyLength,
    WireFault::BadCheckSum,
    WireFault::SohCorrupt,
    WireFault::Truncate,
    WireFault::SplitChunks,
    WireFault::GarbagePad,
];

fn gen_wire_corrupt(rng: &mut Rng, options: &Options, case_idx: usize, index: usize) -> TestCase {
    let case_num = case_idx + 1;
    let msg_type = pick_msg_type(rng, options, false);
    let fields = base_template(options, &msg_type, case_num);
    let seq = options
        .first_seq
        .saturating_add(u64::try_from(case_idx).unwrap_or(0));
    let mut frame = build_valid_frame(options, &msg_type, &fields, seq);

    let faults = pick_wire_faults(rng);
    let mut should_split = false;
    let mut notes = Vec::with_capacity(faults.len());
    for fault in faults {
        if fault == WireFault::SplitChunks {
            should_split = true;
        } else {
            notes.push(apply_wire_corruption(rng, &mut frame, fault));
        }
    }

    let chunks = if should_split {
        let parts = split_into_chunks(rng, &frame);
        notes.push(format!("split into {} chunks", parts.len()));
        parts
    } else {
        vec![frame]
    };

    let strategy = FuzzStrategy::WireCorrupt;
    let summary = notes.join(" + ");
    TestCase {
        id: format!("fuzz_{case_num:04}"),
        index,
        category: Category::RandomFuzz,
        title: format!("Random [{}] 35={msg_type} · {summary}", strategy.title()),
        detail: format!("Wire-corrupted 35={msg_type} frame: {summary}"),
        msg_type,
        disruptive: true,
        flag_if_accepted: false,
        random_case: Some(case_num),
        wire: WireMode::RawChunks {
            chunks,
            advance_seq: true,
        },
    }
}

fn pick_wire_faults(rng: &mut Rng) -> Vec<WireFault> {
    let first_idx = rng.range(WIRE_FAULTS.len());
    let mut picked = vec![WIRE_FAULTS[first_idx]];
    if rng.chance(1, 2) && WIRE_FAULTS.len() > 1 {
        let offset = 1 + rng.range(WIRE_FAULTS.len() - 1);
        let second_idx = (first_idx + offset) % WIRE_FAULTS.len();
        picked.push(WIRE_FAULTS[second_idx]);
    }
    picked
}

fn build_valid_frame(
    options: &Options,
    msg_type: &str,
    fields: &[(u32, String)],
    seq: u64,
) -> Vec<u8> {
    let mut body = String::with_capacity(256);
    let _ = write!(
        body,
        "35={msg_type}\x0149={}\x0156={}\x0134={seq}\x0152={SAMPLE_TRANSACT_TIME}\x01",
        options.sender, options.target
    );
    for (tag, val) in fields {
        let _ = write!(body, "{tag}={val}\x01");
    }
    let mut frame = Vec::with_capacity(body.len() + 40);
    let head = format!(
        "8={}\x019={}\x01",
        options.version.begin_string(),
        body.len()
    );
    frame.extend_from_slice(head.as_bytes());
    frame.extend_from_slice(body.as_bytes());
    let sum: u32 = frame.iter().map(|&b| u32::from(b)).sum();
    let checksum = format!("10={:03}\x01", sum % 256);
    frame.extend_from_slice(checksum.as_bytes());
    frame
}

fn apply_wire_corruption(rng: &mut Rng, frame: &mut Vec<u8>, fault: WireFault) -> String {
    match fault {
        WireFault::ByteFlipOrUtf8 => corrupt_bytes_or_utf8(rng, frame),
        WireFault::BadBodyLength => corrupt_body_length(rng, frame),
        WireFault::BadCheckSum => corrupt_checksum(rng, frame),
        WireFault::SohCorrupt => corrupt_soh(rng, frame),
        WireFault::Truncate => {
            if frame.len() > 4 {
                let cut = rng.range_inclusive(2, frame.len() - 2);
                frame.truncate(cut);
                format!("truncated to {cut}B")
            } else {
                "short frame".into()
            }
        }
        WireFault::GarbagePad => pad_garbage_bytes(rng, frame),
        WireFault::SplitChunks => "chunked".into(),
    }
}

fn corrupt_bytes_or_utf8(rng: &mut Rng, frame: &mut Vec<u8>) -> String {
    if frame.is_empty() {
        frame.extend_from_slice(&[0x00, 0xFF, 0xC0, 0xAF]);
        return "injected NUL/invalid UTF-8".into();
    }
    match rng.range(3) {
        0 => {
            let flips = rng.range_inclusive(1, 3);
            for _ in 0..flips {
                let pos = rng.range(frame.len());
                let mask = u8::try_from(1 + rng.range(255)).unwrap_or(0xFF);
                frame[pos] ^= mask;
            }
            format!("flipped {flips} byte(s)")
        }
        1 => {
            let pos = rng.range(frame.len());
            frame.insert(pos, 0x00);
            format!("injected NUL at offset {pos}")
        }
        _ => {
            let pos = rng.range(frame.len());
            frame.splice(pos..pos, [0xFF, 0xC0, 0xAF]);
            format!("injected invalid UTF-8 at offset {pos}")
        }
    }
}

fn corrupt_body_length(rng: &mut Rng, frame: &mut Vec<u8>) -> String {
    let bad = match rng.range(5) {
        0 => (frame.len() + rng.range_inclusive(15, 90)).to_string(),
        1 => frame
            .len()
            .saturating_sub(rng.range_inclusive(5, 25))
            .to_string(),
        2 => "-5".into(),
        3 => "9999999".into(),
        _ => "BADLEN".into(),
    };
    replace_tag_value(frame, b"\x019=", bad.as_bytes(), false);
    format!("bad BodyLength 9={bad}")
}

fn corrupt_checksum(rng: &mut Rng, frame: &mut Vec<u8>) -> String {
    match rng.range(4) {
        0 => {
            replace_tag_value(frame, b"\x0110=", b"999", true);
            "bad CheckSum 10=999".into()
        }
        1 => {
            replace_tag_value(frame, b"\x0110=", b"1", true);
            "short CheckSum 10=1".into()
        }
        2 => {
            replace_tag_value(frame, b"\x0110=", b"ABC", true);
            "alpha CheckSum 10=ABC".into()
        }
        _ => {
            if let Some(pos) = find_subslice(frame, b"\x0110=", true) {
                frame.truncate(pos + 1);
            }
            "stripped CheckSum (10)".into()
        }
    }
}

fn corrupt_soh(rng: &mut Rng, frame: &mut Vec<u8>) -> String {
    let mut positions: Vec<usize> = frame
        .iter()
        .enumerate()
        .filter_map(|(idx, &b)| (b == 0x01).then_some(idx))
        .collect();
    if positions.is_empty() {
        return "no SOH found".into();
    }
    let edits = rng.range_inclusive(1, 3).min(positions.len());
    let strip = rng.chance(1, 2);
    let mut chosen = Vec::with_capacity(edits);
    for _ in 0..edits {
        let pick_idx = rng.range(positions.len());
        chosen.push(positions.swap_remove(pick_idx));
    }
    chosen.sort_unstable_by(|a, b| b.cmp(a));
    for pos in chosen {
        if strip {
            frame.remove(pos);
        } else {
            frame.insert(pos, 0x01);
        }
    }
    if strip {
        format!("stripped {edits} SOH byte(s)")
    } else {
        format!("doubled {edits} SOH byte(s)")
    }
}

fn pad_garbage_bytes(rng: &mut Rng, frame: &mut Vec<u8>) -> String {
    let len = rng.range_inclusive(4, 20);
    let garbage = rng.random_bytes(len);
    match rng.range(3) {
        0 => {
            frame.splice(0..0, garbage);
            format!("prepended {len}B garbage")
        }
        1 => {
            frame.extend_from_slice(&garbage);
            format!("appended {len}B garbage")
        }
        _ => {
            let tail = rng.random_bytes(len);
            frame.splice(0..0, garbage);
            frame.extend_from_slice(&tail);
            format!("wrapped with {len}B garbage")
        }
    }
}

fn replace_tag_value(frame: &mut Vec<u8>, tag_prefix: &[u8], replacement: &[u8], from_end: bool) {
    let Some(start) = find_subslice(frame, tag_prefix, from_end) else {
        return;
    };
    let val_start = start + tag_prefix.len();
    let Some(rel_end) = frame[val_start..].iter().position(|&b| b == 0x01) else {
        return;
    };
    let val_end = val_start + rel_end;
    frame.splice(val_start..val_end, replacement.iter().copied());
}

fn find_subslice(haystack: &[u8], needle: &[u8], from_end: bool) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let mut windows = haystack.windows(needle.len());
    if from_end {
        windows.rposition(|window| window == needle)
    } else {
        windows.position(|window| window == needle)
    }
}

fn split_into_chunks(rng: &mut Rng, frame: &[u8]) -> Vec<Vec<u8>> {
    if frame.is_empty() {
        return vec![Vec::new()];
    }
    let target = rng.range_inclusive(3, 8).min(frame.len());
    let mut chunks = Vec::with_capacity(target);
    let mut offset = 0;
    for remaining in (1..=target).rev() {
        if remaining == 1 {
            chunks.push(frame[offset..].to_vec());
            break;
        }
        let max_take = frame.len() - offset - (remaining - 1);
        let max_extra = max_take.saturating_sub(1).min(24);
        let take = 1 + rng.range(max_extra + 1);
        chunks.push(frame[offset..offset + take].to_vec());
        offset += take;
    }
    chunks
}
