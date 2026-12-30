use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use fix_codec::{Encoder, Fields, UtcMillis, tag, write_utc_timestamp};
use fix_dict::{
    MessageView, Strictness, ValidationError, ValidationErrors, VenueDictionary, Version,
    schema::{Dictionary, FieldType},
    validate,
};
use serde::{Deserialize, Serialize};

use super::{
    Application, FIELDS_MAX, MESSAGE_MAX, SESSION_ENVELOPE_TAGS, TEXT_MAX, positive_decimal,
    reserved, wire_text,
};
use crate::dialect::Dialect;
use crate::{Result, invalid};

static RAW_ID_SEQ: AtomicU64 = AtomicU64::new(1);
static RAW_EXEC_SEQ: AtomicU64 = AtomicU64::new(1);
static RAW_ORDER_SEQ: AtomicU64 = AtomicU64::new(1);
static RAW_TAG_SEQ: AtomicU64 = AtomicU64::new(1);
static RAW_GEN_COUNTER: AtomicU64 = AtomicU64::new(1);

const fn default_true() -> bool {
    true
}

/// Built-in Raw FIX samples shared by Desktop and Web UIs.
pub const RAW_SAMPLES: &[(&str, &str)] = &[
    ("D", "New Order (35=D)"),
    ("G", "Replace Request (35=G)"),
    ("F", "Cancel Request (35=F)"),
    ("8", "Exec Report · Ack (35=8)"),
    ("8_fill", "Exec Report · Fill (35=8)"),
    ("8_rpld", "Exec Report · RPLD (35=8)"),
    ("8_cxld", "Exec Report · CXLD (35=8)"),
    ("9", "Cancel Reject (35=9)"),
];

/// Inline dynamic placeholder tokens supported in any Raw FIX tag value.
pub const RAW_PLACEHOLDERS: &[(&str, &str)] = &[
    ("{{EXEC_ID}}", "Fresh ExecID (17) on every send"),
    ("{{CLORD_ID}}", "Fresh ClOrdID (11) on every send"),
    ("{{ORDER_ID}}", "Fresh OrderID (37) on every send"),
    (
        "{{ID}}",
        "Fresh unique ID on every send (or {{ID:PREFIX-}})",
    ),
    ("{{NOW}}", "Current UTC timestamp (YYYYMMDD-HH:MM:SS.sss)"),
    ("{{TODAY}}", "Current UTC date (YYYYMMDD)"),
    ("{{SEQ}}", "Independent monotonic counter (1, 2, 3, …)"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawDelimiter {
    #[default]
    Pipe,
    Soh,
    Semicolon,
    Newline,
    Tab,
    Custom,
}

impl RawDelimiter {
    pub const ALL: [Self; 6] = [
        Self::Pipe,
        Self::Soh,
        Self::Semicolon,
        Self::Newline,
        Self::Tab,
        Self::Custom,
    ];

    pub fn parse_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "pipe" | "|" => Self::Pipe,
            "soh" | "^a" | "\\x01" | "\x01" => Self::Soh,
            "semicolon" | ";" => Self::Semicolon,
            "newline" | "\\n" | "\n" | "line" | "lines" => Self::Newline,
            "tab" | "\\t" | "\t" => Self::Tab,
            _ => Self::Custom,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Pipe => "pipe",
            Self::Soh => "soh",
            Self::Semicolon => "semicolon",
            Self::Newline => "newline",
            Self::Tab => "tab",
            Self::Custom => "custom",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pipe => "Pipe (|)",
            Self::Soh => "SOH (^A / \\x01)",
            Self::Semicolon => "Semicolon (;)",
            Self::Newline => "Newline (\\n)",
            Self::Tab => "Tab (\\t)",
            Self::Custom => "Custom",
        }
    }

    pub fn display_token(self, custom: &str) -> String {
        match self {
            Self::Pipe => "|".into(),
            Self::Soh => "^A".into(),
            Self::Semicolon => ";".into(),
            Self::Newline => "\\n".into(),
            Self::Tab => "\\t".into(),
            Self::Custom => {
                if custom.is_empty() {
                    "(custom)".into()
                } else {
                    custom.to_owned()
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Independent raw FIX generator flags.
pub struct RawFixOptions {
    #[serde(default)]
    pub delimiter: RawDelimiter,
    #[serde(default)]
    pub custom_delimiter: String,
    #[serde(default)]
    pub auto_cl_ord_id: bool,
    #[serde(default)]
    pub auto_exec_id: bool,
    #[serde(default)]
    pub auto_order_id: bool,
    #[serde(default = "default_true")]
    pub auto_transact_time: bool,
    /// Optional comma/semicolon-separated custom tag numbers to auto-generate fresh IDs for.
    #[serde(default)]
    pub auto_tags: String,
    #[serde(default)]
    pub skip_dict_validation: bool,
}

impl Default for RawFixOptions {
    fn default() -> Self {
        Self {
            delimiter: RawDelimiter::Pipe,
            custom_delimiter: String::new(),
            auto_cl_ord_id: false,
            auto_exec_id: false,
            auto_order_id: false,
            auto_transact_time: true,
            auto_tags: String::new(),
            skip_dict_validation: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawValidationSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawValidationIssue {
    pub severity: RawValidationSeverity,
    pub tag: Option<u32>,
    pub field_name: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawFieldStatus {
    Ok,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawParsedField {
    pub tag: u32,
    pub name: String,
    pub value: String,
    pub enum_label: Option<String>,
    pub auto_generated: bool,
    pub status: RawFieldStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawFixAnalysis {
    pub msg_type: Option<String>,
    pub msg_name: Option<String>,
    pub fields: Vec<RawParsedField>,
    pub stripped_tags: Vec<u32>,
    pub issues: Vec<RawValidationIssue>,
    pub suggested_delimiter: Option<RawDelimiter>,
    pub wire_preview: String,
    pub can_send: bool,
    pub error_count: usize,
    pub warning_count: usize,
}

pub fn fresh_cl_ord_id(time: UtcMillis) -> String {
    let seq = RAW_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("RAW-{}-{seq}", time.0)
}

pub fn fresh_exec_id(time: UtcMillis) -> String {
    let seq = RAW_EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("RAW-EX-{}-{seq}", time.0)
}

pub fn fresh_order_id(time: UtcMillis) -> String {
    let seq = RAW_ORDER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("RAW-ORD-{}-{seq}", time.0)
}

pub fn fresh_tag_id(tag_num: u32, time: UtcMillis) -> String {
    let seq = RAW_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("RAW-T{tag_num}-{}-{seq}", time.0)
}

fn fresh_prefixed_id(prefix: &str, time: UtcMillis) -> String {
    let seq = RAW_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{}-{seq}", time.0)
}

fn next_gen_seq() -> u64 {
    RAW_GEN_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Returns a valid starter pipe-delimited raw FIX message for the given version and sample key.
pub fn sample_raw_fix(version: Version, kind: &str) -> String {
    let is_42 = version == Version::Fix42;
    match kind {
        "G" => {
            "35=G|11=RAW-RPL-1|41=ORIG-CLORD-1|21=1|55=AAPL|54=1|38=100|40=2|44=196.00|59=0".into()
        }
        "F" => "35=F|11=RAW-CXL-1|41=ORIG-CLORD-1|55=AAPL|54=1|38=100".into(),
        "8" => {
            if is_42 {
                "35=8|37=ORD-1|17=EX-1|20=0|11=RAW-ORD-1|150=0|39=0|55=AAPL|54=1|38=100|40=2|44=195.50|151=100|14=0|6=0|32=0|31=0"
                    .into()
            } else {
                "35=8|37=ORD-1|17=EX-1|11=RAW-ORD-1|150=0|39=0|55=AAPL|54=1|38=100|40=2|44=195.50|151=100|14=0|6=0"
                    .into()
            }
        }
        "8_fill" => {
            if is_42 {
                "35=8|37=ORD-1|17={{EXEC_ID}}|20=0|11=RAW-ORD-1|150=2|39=2|55=AAPL|54=1|38=100|40=2|44=195.50|32=100|31=195.50|151=0|14=100|6=195.50"
                    .into()
            } else {
                "35=8|37=ORD-1|17={{EXEC_ID}}|11=RAW-ORD-1|150=F|39=2|55=AAPL|54=1|38=100|40=2|44=195.50|32=100|31=195.50|151=0|14=100|6=195.50"
                    .into()
            }
        }
        "8_rpld" => {
            if is_42 {
                "35=8|37=ORD-1|17={{EXEC_ID}}|20=0|11=RAW-RPL-1|41=ORIG-CLORD-1|150=5|39=5|55=AAPL|54=1|38=100|40=2|44=196.00|151=100|14=0|6=0|32=0|31=0"
                    .into()
            } else {
                let status = if version == Version::Fix44 { "0" } else { "5" };
                format!(
                    "35=8|37=ORD-1|17={{{{EXEC_ID}}}}|11=RAW-RPL-1|41=ORIG-CLORD-1|150=5|39={status}|55=AAPL|54=1|38=100|40=2|44=196.00|151=100|14=0|6=0"
                )
            }
        }
        "8_cxld" => {
            if is_42 {
                "35=8|37=ORD-1|17={{EXEC_ID}}|20=0|11=RAW-CXL-1|41=ORIG-CLORD-1|150=4|39=4|55=AAPL|54=1|38=100|151=0|14=0|6=0|32=0|31=0"
                    .into()
            } else {
                "35=8|37=ORD-1|17={{EXEC_ID}}|11=RAW-CXL-1|41=ORIG-CLORD-1|150=4|39=4|55=AAPL|54=1|38=100|151=0|14=0|6=0"
                    .into()
            }
        }
        "9" => "35=9|37=ORD-1|11=RAW-CXL-1|41=ORIG-CLORD-1|39=0|434=1|102=0|58=Too late to cancel"
            .into(),
        _ => "35=D|11=RAW-ORD-1|21=1|55=AAPL|54=1|38=100|40=2|44=195.50|59=0".into(),
    }
}

/// Builds a starter raw FIX reply (e.g. `35=8` Ack/RPLD/CXLD/Status) from a selected timeline
/// message so QA can immediately edit and send responses in Raw FIX.
#[allow(clippy::too_many_lines)]
pub fn raw_reply_from_wire(
    dialect: impl Into<Dialect>,
    raw: &[u8],
    delimiter: RawDelimiter,
    custom: &str,
) -> String {
    let dialect = dialect.into();
    let mut decoder = dialect.decoder();
    let Ok(msg) = decoder.decode(raw) else {
        return format_wire_with_delimiter(raw, delimiter, custom);
    };
    let kind = std::str::from_utf8(msg.msg_type()).unwrap_or_default();
    let fields = msg.fields();
    let val = |t: u32| -> String {
        fields
            .get(t)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default()
            .to_owned()
    };
    let is_42 = dialect.version() == Version::Fix42;
    let sep = match delimiter {
        RawDelimiter::Soh => "^A",
        RawDelimiter::Semicolon => ";",
        RawDelimiter::Newline => "\n",
        RawDelimiter::Tab => "\t",
        RawDelimiter::Custom if !custom.is_empty() && !custom.contains('=') => custom,
        RawDelimiter::Pipe | RawDelimiter::Custom => "|",
    };
    let order_id = {
        let existing = val(37);
        if existing.is_empty() {
            "ORD-1".to_owned()
        } else {
            existing
        }
    };
    let qty = val(38);
    let mut pairs: Vec<String> = match kind {
        "D" | "AB" => {
            let mut p = vec![
                "35=8".into(),
                format!("37={order_id}"),
                "17={{EXEC_ID}}".into(),
            ];
            if is_42 {
                p.push("20=0".into());
            }
            if !val(11).is_empty() {
                p.push(format!("11={}", val(11)));
            }
            p.push("150=0".into());
            p.push("39=0".into());
            p
        }
        "G" | "AC" => {
            let status = if dialect.version() == Version::Fix44 {
                "0"
            } else {
                "5"
            };
            let mut p = vec![
                "35=8".into(),
                format!("37={order_id}"),
                "17={{EXEC_ID}}".into(),
            ];
            if is_42 {
                p.push("20=0".into());
            }
            if !val(11).is_empty() {
                p.push(format!("11={}", val(11)));
            }
            if !val(41).is_empty() {
                p.push(format!("41={}", val(41)));
            }
            p.push("150=5".into());
            p.push(format!("39={status}"));
            p
        }
        "F" => {
            let mut p = vec![
                "35=8".into(),
                format!("37={order_id}"),
                "17={{EXEC_ID}}".into(),
            ];
            if is_42 {
                p.push("20=0".into());
            }
            if !val(11).is_empty() {
                p.push(format!("11={}", val(11)));
            }
            if !val(41).is_empty() {
                p.push(format!("41={}", val(41)));
            }
            p.push("150=4".into());
            p.push("39=4".into());
            p
        }
        "H" => {
            let mut p = vec!["35=8".into(), format!("37={order_id}"), "17=0".into()];
            if is_42 {
                p.push("20=3".into());
                p.push("150=0".into());
            } else {
                p.push("150=I".into());
            }
            if !val(11).is_empty() {
                p.push(format!("11={}", val(11)));
            }
            if !val(790).is_empty() {
                p.push(format!("790={}", val(790)));
            }
            p.push("39=0".into());
            p
        }
        _ => return format_wire_with_delimiter(raw, delimiter, custom),
    };
    for tag_num in [55, 54, 38, 40, 44] {
        let v = val(tag_num);
        if !v.is_empty() {
            pairs.push(format!("{tag_num}={v}"));
        }
    }
    let leaves = if kind == "F" {
        "0".to_owned()
    } else if !qty.is_empty() {
        qty
    } else {
        "0".to_owned()
    };
    pairs.push(format!("151={leaves}"));
    pairs.push("14=0".into());
    pairs.push("6=0".into());
    if is_42 && kind != "H" {
        pairs.push("32=0".into());
        pairs.push("31=0".into());
    }
    pairs.join(sep)
}

/// Converts raw SOH-delimited FIX bytes (e.g. from timeline history) into delimited text.
pub fn format_wire_with_delimiter(raw: &[u8], delimiter: RawDelimiter, custom: &str) -> String {
    let sep = match delimiter {
        RawDelimiter::Soh => "^A",
        RawDelimiter::Semicolon => ";",
        RawDelimiter::Newline => "\n",
        RawDelimiter::Tab => "\t",
        RawDelimiter::Custom if !custom.is_empty() && !custom.contains('=') => custom,
        RawDelimiter::Pipe | RawDelimiter::Custom => "|",
    };
    let mut out = String::with_capacity(raw.len());
    for &byte in raw {
        if byte == 1 {
            out.push_str(sep);
        } else if (32..=126).contains(&byte) {
            out.push(char::from(byte));
        }
    }
    if delimiter == RawDelimiter::Newline {
        out.trim_end_matches('\n').to_owned()
    } else {
        out
    }
}

/// Detects the most likely delimiter in `input` when it differs from `current`.
pub fn detect_delimiter(input: &str, current: RawDelimiter) -> Option<RawDelimiter> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_soh = trimmed.contains('\x01')
        || trimmed.contains("^A")
        || trimmed.contains("\\x01")
        || trimmed.contains('\u{2401}');
    if has_soh && current != RawDelimiter::Soh {
        return Some(RawDelimiter::Soh);
    }
    if trimmed.contains('|') && current != RawDelimiter::Pipe {
        return Some(RawDelimiter::Pipe);
    }
    if trimmed.contains(';') && current != RawDelimiter::Semicolon {
        return Some(RawDelimiter::Semicolon);
    }
    if trimmed.contains('\t') && current != RawDelimiter::Tab {
        return Some(RawDelimiter::Tab);
    }
    let eq_lines = trimmed
        .lines()
        .filter(|line| line.trim().contains('='))
        .count();
    if eq_lines >= 2 && current != RawDelimiter::Newline {
        return Some(RawDelimiter::Newline);
    }
    None
}

/// Analyzes and validates a raw delimited FIX message for live UI feedback and send gating.
#[allow(clippy::too_many_lines)]
pub fn analyze_raw_fix(
    dialect: impl Into<Dialect>,
    sender: &str,
    target: &str,
    input: &str,
    options: &RawFixOptions,
) -> RawFixAnalysis {
    let dialect = dialect.into();
    let dict = dialect.dictionary();
    let mut state = ParseState::default();
    parse_raw_tokens(dialect, sender, target, input, options, &mut state);

    let msg_name = state
        .msg_type
        .as_deref()
        .and_then(|kind| dict.message(kind).map(|m| m.name.to_owned()));

    let effective = apply_auto_fields(
        dialect,
        state.msg_type.as_deref(),
        &state.body,
        options,
        &mut state.issues,
    );
    let mut tag_status = BTreeMap::<u32, RawFieldStatus>::new();
    for entry in &effective {
        if let Some(err) = &entry.placeholder_error {
            mark_status(&mut tag_status, entry.tag, RawFieldStatus::Error);
            push_issue(
                &mut state.issues,
                RawValidationSeverity::Error,
                Some(entry.tag),
                dict.field(entry.tag).map(|f| f.name.to_owned()),
                err.clone(),
            );
        }
    }
    if effective.len() > FIELDS_MAX - 8 {
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            format!(
                "Message has {} body fields after auto-generation (maximum {}).",
                effective.len(),
                FIELDS_MAX - 8
            ),
        );
    }

    if let Some(kind) = state.msg_type.as_deref()
        && !state.msg_type_invalid
        && effective.len() <= FIELDS_MAX - 8
    {
        validate_dictionary_and_semantics(
            dialect,
            sender,
            target,
            kind,
            &effective,
            options,
            &mut state.issues,
            &mut tag_status,
        );
    }

    let fields = build_parsed_fields(dict, &effective, &tag_status);
    let wire_preview = build_wire_preview(
        dialect,
        sender,
        target,
        state.msg_type.as_deref(),
        &effective,
    );
    let suggested_delimiter = suggest_delimiter(input, options, &state);
    let error_count = state
        .issues
        .iter()
        .filter(|i| i.severity == RawValidationSeverity::Error)
        .count();
    let warning_count = state
        .issues
        .iter()
        .filter(|i| i.severity == RawValidationSeverity::Warning)
        .count();

    RawFixAnalysis {
        msg_type: state.msg_type,
        msg_name,
        fields,
        stripped_tags: state.stripped_tags,
        issues: state.issues,
        suggested_delimiter,
        wire_preview,
        can_send: error_count == 0,
        error_count,
        warning_count,
    }
}

/// Parses, validates, and converts a raw delimited FIX message into a sendable `Application`.
pub fn build_raw_application(
    dialect: impl Into<Dialect>,
    sender: &str,
    target: &str,
    input: &str,
    options: &RawFixOptions,
    time: UtcMillis,
) -> Result<Application> {
    let dialect = dialect.into();
    let analysis = analyze_raw_fix(dialect, sender, target, input, options);
    if !analysis.can_send {
        let first = analysis
            .issues
            .iter()
            .find(|issue| issue.severity == RawValidationSeverity::Error)
            .map_or_else(
                || "Raw FIX message failed validation.".to_owned(),
                |issue| issue.message.clone(),
            );
        return Err(invalid(first));
    }
    let Some(msg_type) = analysis.msg_type else {
        return Err(invalid("Missing MsgType (tag 35)."));
    };
    let mut state = ParseState::default();
    parse_raw_tokens(dialect, sender, target, input, options, &mut state);
    let effective = apply_auto_fields(
        dialect,
        Some(&msg_type),
        &state.body,
        options,
        &mut state.issues,
    );
    let mut timestamp = [0u8; 21];
    let utc_now = String::from_utf8_lossy(write_utc_timestamp(time, &mut timestamp)).into_owned();
    let utc_today = utc_now.get(..8).unwrap_or("20260101").to_owned();
    let mut final_fields = Vec::with_capacity(effective.len());
    for entry in effective {
        let value = match entry.auto {
            AutoKind::None => entry.value,
            AutoKind::ClOrdId => fresh_cl_ord_id(time),
            AutoKind::ExecId => fresh_exec_id(time),
            AutoKind::OrderId => fresh_order_id(time),
            AutoKind::CustomTag(tag_num) => fresh_tag_id(tag_num, time),
            AutoKind::TransactTime => utc_now.clone(),
            AutoKind::Placeholder => {
                expand_placeholders_for_send(&entry.raw_value, time, &utc_now, &utc_today)
                    .map_err(invalid)?
            }
        };
        final_fields.push((entry.tag, value));
    }
    Application::new(dialect, &msg_type, final_fields)
}

#[derive(Default)]
struct ParseState {
    msg_type: Option<String>,
    msg_type_invalid: bool,
    body: Vec<(u32, String)>,
    stripped_tags: Vec<u32>,
    issues: Vec<RawValidationIssue>,
    token_count: usize,
    has_syntax_error: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoKind {
    None,
    ClOrdId,
    ExecId,
    OrderId,
    CustomTag(u32),
    TransactTime,
    Placeholder,
}

struct EffectiveField {
    tag: u32,
    /// Display value for parsed table & wire preview.
    value: String,
    /// Original unexpanded value (for placeholder resolution on Send).
    raw_value: String,
    /// Synthetic FIX-valid value used during dictionary validation.
    synth_value: Option<String>,
    auto: AutoKind,
    placeholder_error: Option<String>,
}

fn parse_raw_tokens(
    dialect: Dialect,
    sender: &str,
    target: &str,
    input: &str,
    options: &RawFixOptions,
    state: &mut ParseState,
) {
    if input.len() > MESSAGE_MAX {
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            "Raw FIX message exceeds the 16 KiB limit.",
        );
        return;
    }
    let Some(tokens) = split_tokens(input, options, &mut state.issues) else {
        return;
    };
    if tokens.is_empty() {
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            "Enter a delimited FIX message (e.g. 35=D|11=ORD-1|55=AAPL|54=1|38=100|40=2|44=195.50).",
        );
        return;
    }
    state.token_count = tokens.len();
    let dict = dialect.dictionary();
    let mut pasted_sender: Option<String> = None;
    let mut pasted_target: Option<String> = None;
    for (idx, token) in tokens.iter().enumerate() {
        process_token(
            dict,
            dialect,
            options,
            idx + 1,
            token,
            state,
            &mut pasted_sender,
            &mut pasted_target,
        );
    }
    check_header_mismatches(
        sender,
        target,
        pasted_sender.as_deref(),
        pasted_target.as_deref(),
        state,
    );
    check_msg_type_and_limits(state);
    check_header_groups(dialect, state);
}

fn split_tokens(
    input: &str,
    options: &RawFixOptions,
    issues: &mut Vec<RawValidationIssue>,
) -> Option<Vec<String>> {
    if options.delimiter == RawDelimiter::Custom {
        if options.custom_delimiter.is_empty() {
            push_issue(
                issues,
                RawValidationSeverity::Error,
                None,
                None,
                "Enter a custom delimiter.",
            );
            return None;
        }
        if options.custom_delimiter.contains('=') {
            push_issue(
                issues,
                RawValidationSeverity::Error,
                None,
                None,
                "Delimiter cannot contain '=' (reserved for Tag=Value).",
            );
            return None;
        }
    }
    let keep_spaces = options.delimiter == RawDelimiter::Custom
        && options
            .custom_delimiter
            .chars()
            .any(|c| c == ' ' || c == '\t');
    let clean = |part: &str| -> String {
        if keep_spaces {
            part.trim_matches(['\r', '\n']).to_owned()
        } else {
            part.trim().to_owned()
        }
    };
    let parts: Vec<String> = match options.delimiter {
        RawDelimiter::Pipe => input.split('|').map(clean).collect(),
        RawDelimiter::Soh => {
            let normalized = input
                .replace("\\x01", "\x01")
                .replace("^A", "\x01")
                .replace('\u{2401}', "\x01");
            normalized.split('\x01').map(clean).collect()
        }
        RawDelimiter::Semicolon => input.split(';').map(clean).collect(),
        RawDelimiter::Newline => input.lines().map(|s| s.trim().to_owned()).collect(),
        RawDelimiter::Tab => input
            .split('\t')
            .map(|s| s.trim_matches(['\r', '\n', ' ']).to_owned())
            .collect(),
        RawDelimiter::Custom => input
            .split(options.custom_delimiter.as_str())
            .map(clean)
            .collect(),
    };
    Some(parts.into_iter().filter(|s| !s.is_empty()).collect())
}

#[allow(clippy::too_many_arguments)]
fn process_token(
    dict: &Dictionary,
    dialect: Dialect,
    options: &RawFixOptions,
    position: usize,
    token: &str,
    state: &mut ParseState,
    pasted_sender: &mut Option<String>,
    pasted_target: &mut Option<String>,
) {
    let Some((raw_tag, raw_val)) = token.split_once('=') else {
        state.has_syntax_error = true;
        let snippet: String = token.chars().take(32).collect();
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            format!("Token #{position} '{snippet}' is missing '=' (expected Tag=Value)."),
        );
        return;
    };
    let trimmed_tag = raw_tag.trim();
    let Ok(tag_num) = trimmed_tag.parse::<u32>() else {
        state.has_syntax_error = true;
        let snippet: String = trimmed_tag.chars().take(24).collect();
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            format!("Token #{position} has non-numeric tag '{snippet}'."),
        );
        return;
    };
    if tag_num == 0 || !trimmed_tag.bytes().all(|b| b.is_ascii_digit()) {
        state.has_syntax_error = true;
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            None,
            format!("Token #{position} tag must be a positive integer."),
        );
        return;
    }
    let field_name = dict.field(tag_num).map(|f| f.name.to_owned());
    let val = raw_val.trim_matches(['\r', '\n']);
    if !validate_token_value(tag_num, field_name.as_deref(), val, options, state) {
        return;
    }
    classify_parsed_tag(
        dialect,
        tag_num,
        field_name,
        val,
        state,
        pasted_sender,
        pasted_target,
    );
}

fn validate_token_value(
    tag_num: u32,
    field_name: Option<&str>,
    val: &str,
    options: &RawFixOptions,
    state: &mut ParseState,
) -> bool {
    if val.is_empty() {
        state.has_syntax_error = true;
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            field_name.map(str::to_owned),
            format!("Tag {tag_num} has an empty value."),
        );
        return false;
    }
    if val.contains('\x01') {
        state.has_syntax_error = true;
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            field_name.map(str::to_owned),
            format!("Tag {tag_num} contains SOH (0x01) bytes — switch delimiter to SOH (^A)."),
        );
        return false;
    }
    if val.contains('\n') || val.contains('\r') {
        state.has_syntax_error = true;
        let sep = options.delimiter.display_token(&options.custom_delimiter);
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            field_name.map(str::to_owned),
            format!(
                "Tag {tag_num} contains a line break — switch delimiter to Newline or separate fields with '{sep}'."
            ),
        );
        return false;
    }
    if !wire_text(val, TEXT_MAX) {
        state.has_syntax_error = true;
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            field_name.map(str::to_owned),
            format!("Tag {tag_num} must contain 1 to {TEXT_MAX} printable ASCII characters."),
        );
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn classify_parsed_tag(
    dialect: Dialect,
    tag_num: u32,
    field_name: Option<String>,
    val: &str,
    state: &mut ParseState,
    pasted_sender: &mut Option<String>,
    pasted_target: &mut Option<String>,
) {
    if tag_num == tag::MSG_TYPE {
        if state.msg_type.is_some() {
            state.msg_type_invalid = true;
            push_issue(
                &mut state.issues,
                RawValidationSeverity::Error,
                Some(35),
                field_name,
                "Duplicate MsgType (tag 35).",
            );
        } else {
            state.msg_type = Some(val.to_owned());
        }
        return;
    }
    if SESSION_ENVELOPE_TAGS.contains(&tag_num) {
        if !state.stripped_tags.contains(&tag_num) {
            state.stripped_tags.push(tag_num);
        }
        if tag_num == tag::BEGIN_STRING && val != dialect.begin_string() {
            push_issue(
                &mut state.issues,
                RawValidationSeverity::Warning,
                Some(8),
                field_name,
                format!(
                    "BeginString 8={val} differs from session {} (session will send 8={}).",
                    dialect.begin_string(),
                    dialect.begin_string()
                ),
            );
        } else if tag_num == tag::SENDER_COMP_ID {
            *pasted_sender = Some(val.to_owned());
        } else if tag_num == tag::TARGET_COMP_ID {
            *pasted_target = Some(val.to_owned());
        }
        return;
    }
    if reserved(dialect, tag_num) {
        let label = field_name.as_deref().map_or_else(
            || format!("Tag {tag_num}"),
            |n| format!("Tag {tag_num} ({n})"),
        );
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            Some(tag_num),
            field_name,
            format!("{label} is a reserved header/trailer or length/data field."),
        );
        return;
    }
    state.body.push((tag_num, val.to_owned()));
}

fn check_header_mismatches(
    sender: &str,
    target: &str,
    pasted_sender: Option<&str>,
    pasted_target: Option<&str>,
    state: &mut ParseState,
) {
    let sender_diff = pasted_sender.is_some_and(|v| !sender.is_empty() && v != sender);
    let target_diff = pasted_target.is_some_and(|v| !target.is_empty() && v != target);
    if sender_diff || target_diff {
        let p_s = pasted_sender.unwrap_or(sender);
        let p_t = pasted_target.unwrap_or(target);
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Info,
            None,
            None,
            format!("CompIDs {p_s} -> {p_t} will be replaced with session {sender} -> {target}."),
        );
    }
    if !state.stripped_tags.is_empty() {
        let tags = state
            .stripped_tags
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Info,
            None,
            None,
            format!("Session-managed header/trailer tags will be regenerated on send: {tags}."),
        );
    }
}

fn check_msg_type_and_limits(state: &mut ParseState) {
    match state.msg_type.as_deref() {
        None => {
            state.msg_type_invalid = true;
            push_issue(
                &mut state.issues,
                RawValidationSeverity::Error,
                Some(35),
                Some("MsgType".into()),
                "Missing MsgType (tag 35), e.g. 35=D for NewOrderSingle.",
            );
        }
        Some(kind) => {
            if kind.is_empty()
                || kind.len() > 16
                || !kind.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                state.msg_type_invalid = true;
                push_issue(
                    &mut state.issues,
                    RawValidationSeverity::Error,
                    Some(35),
                    Some("MsgType".into()),
                    format!("Invalid MsgType '35={kind}': use 1 to 16 letters or digits."),
                );
            } else if tag::msg_type::is_admin(kind.as_bytes()) {
                state.msg_type_invalid = true;
                push_issue(
                    &mut state.issues,
                    RawValidationSeverity::Error,
                    Some(35),
                    Some("MsgType".into()),
                    format!(
                        "MsgType 35={kind} is a session/admin message. Use session controls or enter an application MsgType (e.g. D, G, F, 8)."
                    ),
                );
            }
        }
    }
    if state.body.len() > FIELDS_MAX - 8 {
        push_issue(
            &mut state.issues,
            RawValidationSeverity::Error,
            None,
            None,
            format!(
                "Message has {} body fields (maximum {}).",
                state.body.len(),
                FIELDS_MAX - 8
            ),
        );
    }
}

fn check_header_groups(dialect: Dialect, state: &mut ParseState) {
    let Some(kind) = state.msg_type.as_deref() else {
        return;
    };
    for (number, _) in &state.body {
        if super::header_group(dialect, kind, *number) {
            push_issue(
                &mut state.issues,
                RawValidationSeverity::Error,
                Some(*number),
                dialect
                    .dictionary()
                    .field(*number)
                    .map(|f| f.name.to_owned()),
                format!("Tag {number} is in a header group. Raw FIX cannot send a header group."),
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn apply_auto_fields(
    dialect: Dialect,
    msg_type: Option<&str>,
    body: &[(u32, String)],
    options: &RawFixOptions,
    issues: &mut Vec<RawValidationIssue>,
) -> Vec<EffectiveField> {
    let dict = dialect.dictionary();
    let mut out: Vec<EffectiveField> = body
        .iter()
        .map(|(t, v)| {
            if v.contains("{{") {
                match preview_placeholders(v) {
                    Ok((display, synth)) => EffectiveField {
                        tag: *t,
                        value: display,
                        raw_value: v.clone(),
                        synth_value: Some(synth),
                        auto: AutoKind::Placeholder,
                        placeholder_error: None,
                    },
                    Err(err) => EffectiveField {
                        tag: *t,
                        value: v.clone(),
                        raw_value: v.clone(),
                        synth_value: None,
                        auto: AutoKind::None,
                        placeholder_error: Some(err),
                    },
                }
            } else {
                EffectiveField {
                    tag: *t,
                    value: v.clone(),
                    raw_value: v.clone(),
                    synth_value: None,
                    auto: AutoKind::None,
                    placeholder_error: None,
                }
            }
        })
        .collect();

    let insert_pos = |list: &[EffectiveField]| -> usize {
        msg_type
            .and_then(|kind| dict.message(kind))
            .and_then(|def| list.iter().position(|f| def.body.group(f.tag).is_some()))
            .unwrap_or(list.len())
    };

    let apply_id_tag = |list: &mut Vec<EffectiveField>,
                        tag_num: u32,
                        kind: AutoKind,
                        placeholder: &str,
                        synth: &str,
                        at_front: bool| {
        if let Some(existing) = list.iter_mut().find(|f| f.tag == tag_num) {
            existing.value = placeholder.into();
            existing.synth_value = Some(synth.into());
            existing.auto = kind;
            existing.placeholder_error = None;
        } else {
            let pos = if at_front { 0 } else { insert_pos(list) };
            list.insert(
                pos,
                EffectiveField {
                    tag: tag_num,
                    value: placeholder.into(),
                    raw_value: String::new(),
                    synth_value: Some(synth.into()),
                    auto: kind,
                    placeholder_error: None,
                },
            );
        }
    };

    // A venue can use standard tags for something else. Its value then stays as typed.
    if options.auto_cl_ord_id && dialect.keeps_field(11) {
        apply_id_tag(
            &mut out,
            11,
            AutoKind::ClOrdId,
            "<auto 11>",
            "RAW-AUTO-1",
            true,
        );
    }
    if options.auto_exec_id && dialect.keeps_field(17) {
        apply_id_tag(
            &mut out,
            17,
            AutoKind::ExecId,
            "<auto 17>",
            "RAW-EX-AUTO-1",
            false,
        );
    }
    if options.auto_order_id && dialect.keeps_field(37) {
        apply_id_tag(
            &mut out,
            37,
            AutoKind::OrderId,
            "<auto 37>",
            "RAW-ORD-AUTO-1",
            false,
        );
        push_issue(
            issues,
            RawValidationSeverity::Info,
            Some(37),
            Some("OrderID".into()),
            "Fresh 37 (OrderID) generates a new OrderID on every send; disable it when replying to an existing order.",
        );
    }

    for custom_tag in parse_custom_auto_tags(dialect, &options.auto_tags, issues) {
        if (custom_tag == 11 && options.auto_cl_ord_id)
            || (custom_tag == 17 && options.auto_exec_id)
            || (custom_tag == 37 && options.auto_order_id)
        {
            continue;
        }
        let label = format!("<auto {custom_tag}>");
        let synth = format!("RAW-T{custom_tag}-AUTO-1");
        apply_id_tag(
            &mut out,
            custom_tag,
            AutoKind::CustomTag(custom_tag),
            &label,
            &synth,
            false,
        );
    }

    let timestamp = dialect.keeps_field(60)
        && dict
            .field(60)
            .is_some_and(|field| field.ty == FieldType::UtcTimestamp);
    if options.auto_transact_time && timestamp {
        let requires_60 = msg_type
            .and_then(|kind| dict.message(kind))
            .is_some_and(|def| def.body.required.contains(&60));
        if let Some(existing) = out.iter_mut().find(|f| f.tag == 60) {
            existing.value = "<auto UTC>".into();
            existing.synth_value = Some("20260101-00:00:00.000".into());
            existing.auto = AutoKind::TransactTime;
            existing.placeholder_error = None;
        } else if requires_60 {
            let pos = insert_pos(&out);
            out.insert(
                pos,
                EffectiveField {
                    tag: 60,
                    value: "<auto UTC>".into(),
                    raw_value: String::new(),
                    synth_value: Some("20260101-00:00:00.000".into()),
                    auto: AutoKind::TransactTime,
                    placeholder_error: None,
                },
            );
        }
    }
    if let Some(kind) = msg_type {
        // The checks and the preview read the order that goes on the wire.
        super::header_first(dialect, kind, &mut out, |field| field.tag);
    }
    out
}

fn parse_custom_auto_tags(
    dialect: Dialect,
    raw: &str,
    issues: &mut Vec<RawValidationIssue>,
) -> Vec<u32> {
    let mut tags = Vec::new();
    for token in raw.split([',', ';', ' ', '\t', '\n', '\r']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Ok(num) = token.parse::<u32>() else {
            push_issue(
                issues,
                RawValidationSeverity::Error,
                None,
                None,
                format!("Custom auto-fresh tag '{token}' is not a valid positive tag number."),
            );
            continue;
        };
        if num == 0 || !token.bytes().all(|b| b.is_ascii_digit()) {
            push_issue(
                issues,
                RawValidationSeverity::Error,
                Some(num),
                None,
                format!("Custom auto-fresh tag '{token}' must be a positive integer."),
            );
            continue;
        }
        if num == tag::MSG_TYPE || SESSION_ENVELOPE_TAGS.contains(&num) || reserved(dialect, num) {
            push_issue(
                issues,
                RawValidationSeverity::Error,
                Some(num),
                dialect.dictionary().field(num).map(|f| f.name.to_owned()),
                format!("Custom auto-fresh tag {num} is a reserved header/session tag."),
            );
            continue;
        }
        if !tags.contains(&num) {
            tags.push(num);
        }
    }
    tags
}

enum Placeholder {
    Id(Option<String>),
    ClOrdId,
    ExecId,
    OrderId,
    Now,
    Today,
    Seq,
}

fn parse_placeholder(token: &str) -> std::result::Result<Placeholder, String> {
    let trimmed = token.trim();
    if let Some(prefix) = trimmed
        .strip_prefix("ID:")
        .or_else(|| trimmed.strip_prefix("id:"))
    {
        if !prefix.is_empty() && !wire_text(prefix, 64) {
            return Err(format!(
                "Placeholder '{{{{ID:{prefix}}}}}' prefix must be printable ASCII (up to 64 chars)."
            ));
        }
        return Ok(Placeholder::Id(
            (!prefix.is_empty()).then(|| prefix.to_owned()),
        ));
    }
    match trimmed.to_ascii_uppercase().as_str() {
        "ID" => Ok(Placeholder::Id(None)),
        "CLORD_ID" | "CLORDID" => Ok(Placeholder::ClOrdId),
        "EXEC_ID" | "EXECID" => Ok(Placeholder::ExecId),
        "ORDER_ID" | "ORDERID" => Ok(Placeholder::OrderId),
        "NOW" | "UTC" => Ok(Placeholder::Now),
        "TODAY" | "DATE" => Ok(Placeholder::Today),
        "SEQ" => Ok(Placeholder::Seq),
        _ => Err(format!(
            "Unknown placeholder '{{{{{trimmed}}}}}'. Supported: {{{{ID}}}}, {{{{ID:PREFIX-}}}}, {{{{CLORD_ID}}}}, {{{{EXEC_ID}}}}, {{{{ORDER_ID}}}}, {{{{NOW}}}}, {{{{TODAY}}}}, {{{{SEQ}}}}."
        )),
    }
}

fn preview_placeholders(input: &str) -> std::result::Result<(String, String), String> {
    let mut display = String::with_capacity(input.len());
    let mut synth = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("{{") {
        display.push_str(&rest[..start]);
        synth.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err("Unclosed '{{' placeholder (expected '}}').".into());
        };
        let placeholder = parse_placeholder(&after[..end])?;
        match placeholder {
            Placeholder::Id(Some(prefix)) => {
                let _ = write!(display, "<{prefix}auto>");
                let _ = write!(synth, "{prefix}AUTO-1");
            }
            Placeholder::Id(None) => {
                display.push_str("<auto ID>");
                synth.push_str("RAW-AUTO-1");
            }
            Placeholder::ClOrdId => {
                display.push_str("<auto 11>");
                synth.push_str("RAW-AUTO-1");
            }
            Placeholder::ExecId => {
                display.push_str("<auto 17>");
                synth.push_str("RAW-EX-AUTO-1");
            }
            Placeholder::OrderId => {
                display.push_str("<auto 37>");
                synth.push_str("RAW-ORD-AUTO-1");
            }
            Placeholder::Now => {
                display.push_str("<auto UTC>");
                synth.push_str("20260101-00:00:00.000");
            }
            Placeholder::Today => {
                display.push_str("<today>");
                synth.push_str("20260101");
            }
            Placeholder::Seq => {
                display.push_str("<seq>");
                synth.push('1');
            }
        }
        rest = &after[end + 2..];
    }
    display.push_str(rest);
    synth.push_str(rest);
    Ok((display, synth))
}

fn expand_placeholders_for_send(
    input: &str,
    time: UtcMillis,
    utc_now: &str,
    utc_today: &str,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(input.len() + 24);
    let mut rest = input;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err("Unclosed '{{' placeholder (expected '}}').".into());
        };
        let placeholder = parse_placeholder(&after[..end])?;
        match placeholder {
            Placeholder::Id(Some(prefix)) => out.push_str(&fresh_prefixed_id(&prefix, time)),
            Placeholder::Id(None) | Placeholder::ClOrdId => out.push_str(&fresh_cl_ord_id(time)),
            Placeholder::ExecId => out.push_str(&fresh_exec_id(time)),
            Placeholder::OrderId => out.push_str(&fresh_order_id(time)),
            Placeholder::Now => out.push_str(utc_now),
            Placeholder::Today => out.push_str(utc_today),
            Placeholder::Seq => out.push_str(&next_gen_seq().to_string()),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    if !wire_text(&out, TEXT_MAX) {
        return Err(format!(
            "Expanded value exceeds 1..={TEXT_MAX} printable ASCII characters."
        ));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn validate_dictionary_and_semantics(
    dialect: Dialect,
    sender: &str,
    target: &str,
    kind: &str,
    effective: &[EffectiveField],
    options: &RawFixOptions,
    issues: &mut Vec<RawValidationIssue>,
    tag_status: &mut BTreeMap<u32, RawFieldStatus>,
) {
    let mut encoder = Encoder::new(MESSAGE_MAX);
    let mut body = encoder.start(kind.as_bytes());
    let sender_bytes = if sender.is_empty() { "SENDER" } else { sender };
    let target_bytes = if target.is_empty() { "TARGET" } else { target };
    body.field(tag::SENDER_COMP_ID, sender_bytes.as_bytes());
    body.field(tag::TARGET_COMP_ID, target_bytes.as_bytes());
    body.field(tag::MSG_SEQ_NUM, b"1");
    body.field(tag::SENDING_TIME, b"20260101-00:00:00.000");
    for field in effective {
        let synth = match field.synth_value.as_deref() {
            Some(s) => s.as_bytes(),
            None => field.value.as_bytes(),
        };
        body.field(field.tag, synth);
    }
    let Ok(wire) = body.finish(dialect.begin_string().as_bytes()) else {
        push_issue(
            issues,
            RawValidationSeverity::Error,
            None,
            None,
            "Encoded FIX message exceeds the 16 KiB frame size limit.",
        );
        return;
    };
    let mut decoder = dialect.decoder();
    let Ok(message) = decoder.decode(wire) else {
        return;
    };
    let venue = dialect.validator();
    let dict = dialect.dictionary();
    let dict_sev = if options.skip_dict_validation {
        RawValidationSeverity::Warning
    } else {
        RawValidationSeverity::Error
    };
    let mut errors = ValidationErrors::new();
    let _ = validate(&venue, &message, Strictness::STRICT, &mut errors);
    for &err in errors.as_slice() {
        record_validation_error(
            dict, dialect, kind, effective, err, dict_sev, issues, tag_status,
        );
    }
    check_top_level_duplicates(
        &venue,
        dict,
        kind,
        message.fields(),
        dict_sev,
        issues,
        tag_status,
    );
    if matches!(kind, "D" | "G") && dialect.standard_orders() {
        check_order_semantics(effective, dict_sev, issues, tag_status);
    }
}

#[allow(clippy::too_many_arguments)]
fn record_validation_error(
    dict: &Dictionary,
    dialect: Dialect,
    kind: &str,
    effective: &[EffectiveField],
    err: ValidationError,
    dict_sev: RawValidationSeverity,
    issues: &mut Vec<RawValidationIssue>,
    tag_status: &mut BTreeMap<u32, RawFieldStatus>,
) {
    let (sev, tag_opt, mark, msg) =
        describe_validation_error(dict, dialect, kind, effective, err, dict_sev);
    let field_name = tag_opt.and_then(|t| dict.field(t).map(|f| f.name.to_owned()));
    if let Some(tag) = tag_opt
        && mark
    {
        mark_status(tag_status, tag, field_status_for(sev));
    }
    push_issue(issues, sev, tag_opt, field_name, msg);
}

fn describe_validation_error(
    dict: &Dictionary,
    dialect: Dialect,
    kind: &str,
    effective: &[EffectiveField],
    err: ValidationError,
    dict_sev: RawValidationSeverity,
) -> (RawValidationSeverity, Option<u32>, bool, String) {
    use RawValidationSeverity::Warning as Warn;
    let source = if dialect.is_custom() {
        "the dictionary of this session".to_owned()
    } else {
        format!("the standard {} dictionary", dialect.begin_string())
    };
    let sample = |t: u32| {
        effective
            .iter()
            .find(|f| f.tag == t)
            .map_or("", |f| f.value.as_str())
    };
    let label = |t: u32| format_tag_label(t, dict.field(t).map(|f| f.name));
    match err {
        ValidationError::UnknownMessageType => (
            Warn,
            Some(35),
            false,
            format!("MsgType '35={kind}' is not in {source} (custom message)."),
        ),
        ValidationError::MissingRequired { tag } => (
            dict_sev,
            Some(tag),
            false,
            missing_required_msg(kind, tag, &label(tag)),
        ),
        ValidationError::UnknownTag { tag } => (
            Warn,
            Some(tag),
            true,
            format!("Tag {tag} is not in {source} (custom/broker tag)."),
        ),
        ValidationError::FieldNotAllowed { tag } => (
            Warn,
            Some(tag),
            true,
            format!("{} is not listed on 35={kind}.", label(tag)),
        ),
        ValidationError::ForbiddenField { tag } => (
            dict_sev,
            Some(tag),
            true,
            format!("{} is forbidden on 35={kind}.", label(tag)),
        ),
        ValidationError::ValueNotOfType { tag, ty } => (
            dict_sev,
            Some(tag),
            true,
            format!(
                "{} value '{}' is not a valid {}.",
                label(tag),
                sample(tag),
                ty.name()
            ),
        ),
        ValidationError::ValueNotInEnum { tag } => {
            let hint = enum_valid_hint(dict.field(tag));
            let msg = format!("Invalid value '{}' for {}{hint}.", sample(tag), label(tag));
            (dict_sev, Some(tag), true, msg)
        }
        ValidationError::Group(group_err) => (
            dict_sev,
            None,
            false,
            format!("Repeating group error: {group_err:?}."),
        ),
    }
}

fn missing_required_msg(kind: &str, tag: u32, label: &str) -> String {
    let hint = match tag {
        11 => " — add 11=... or enable Fresh 11",
        17 => " — add 17=... or enable Fresh 17",
        37 => " — add 37=... or enable Fresh 37",
        60 => " — add 60=... or enable Auto 60",
        _ => "",
    };
    format!("Missing required {label} for 35={kind}{hint}.")
}

fn enum_valid_hint(field_def: Option<&fix_dict::schema::FieldDef>) -> String {
    field_def.map_or_default(|f| {
        let choices: Vec<String> = f
            .values
            .iter()
            .take(6)
            .map(|v| format!("{}={}", v.value, v.name))
            .collect();
        if choices.is_empty() {
            String::new()
        } else if f.values.len() > 6 {
            format!(" (valid e.g. {}, …)", choices.join(", "))
        } else {
            format!(" (valid: {})", choices.join(", "))
        }
    })
}

fn check_top_level_duplicates(
    venue: &VenueDictionary,
    dict: &Dictionary,
    kind: &str,
    fields: Fields<'_>,
    dict_sev: RawValidationSeverity,
    issues: &mut Vec<RawValidationIssue>,
    tag_status: &mut BTreeMap<u32, RawFieldStatus>,
) {
    let view: Option<MessageView<'_>> = venue.message(kind);
    let mut seen = BTreeSet::new();
    let mut reported = BTreeSet::new();
    let mut index = 0;
    while let Some((tag_num, _)) = fields.skip(index).iter().next() {
        index += 1;
        let is_envelope = tag_num == tag::MSG_TYPE || SESSION_ENVELOPE_TAGS.contains(&tag_num);
        if !is_envelope && !seen.insert(tag_num) && reported.insert(tag_num) {
            let name = dict.field(tag_num).map(|f| f.name.to_owned());
            let label = format_tag_label(tag_num, name.as_deref());
            mark_status(tag_status, tag_num, field_status_for(dict_sev));
            push_issue(
                issues,
                dict_sev,
                Some(tag_num),
                name,
                format!("Duplicate top-level {label}."),
            );
        }
        if let Some(group_def) = view.and_then(|v| v.group(tag_num))
            && let Ok(Some(group)) = fields.skip(index - 1).group(group_def)
        {
            index += group.entries().map(|entry| entry.len()).sum::<usize>();
        }
    }
}

fn check_order_semantics(
    effective: &[EffectiveField],
    dict_sev: RawValidationSeverity,
    issues: &mut Vec<RawValidationIssue>,
    tag_status: &mut BTreeMap<u32, RawFieldStatus>,
) {
    let get = |t: u32| {
        effective
            .iter()
            .find(|f| f.tag == t)
            .map(|f| f.value.as_str())
    };
    let qty = get(38);
    let cash_qty = get(152);
    if let Some(q) = qty
        && !positive_decimal(q)
    {
        mark_status(tag_status, 38, field_status_for(dict_sev));
        push_issue(
            issues,
            dict_sev,
            Some(38),
            Some("OrderQty".into()),
            format!("OrderQty (38) '{q}' must be a positive number."),
        );
    } else if qty.is_none() && cash_qty.is_none() {
        push_issue(
            issues,
            RawValidationSeverity::Warning,
            Some(38),
            Some("OrderQty".into()),
            "Neither OrderQty (38) nor CashOrderQty (152) is set.",
        );
    }
    let ord_type = get(40);
    if matches!(ord_type, Some("2" | "4")) && get(44).is_none() {
        push_issue(
            issues,
            dict_sev,
            Some(44),
            Some("Price".into()),
            format!(
                "Price (44) is required for Limit / StopLimit orders (40={}).",
                ord_type.unwrap_or_default()
            ),
        );
    }
    if matches!(ord_type, Some("3" | "4")) && get(99).is_none() {
        push_issue(
            issues,
            dict_sev,
            Some(99),
            Some("StopPx".into()),
            format!(
                "StopPx (99) is required for Stop / StopLimit orders (40={}).",
                ord_type.unwrap_or_default()
            ),
        );
    }
    if get(59) == Some("6") && get(432).is_none() && get(126).is_none() {
        push_issue(
            issues,
            RawValidationSeverity::Warning,
            Some(432),
            Some("ExpireDate".into()),
            "TimeInForce=6 (GTD) usually requires ExpireDate (432) or ExpireTime (126).",
        );
    }
}

fn build_parsed_fields(
    dict: &Dictionary,
    effective: &[EffectiveField],
    tag_status: &BTreeMap<u32, RawFieldStatus>,
) -> Vec<RawParsedField> {
    effective
        .iter()
        .map(|entry| {
            let def = dict.field(entry.tag);
            let name = def.map_or_else(|| "Custom".to_owned(), |d| d.name.to_owned());
            let enum_label = if entry.auto == AutoKind::None {
                def.and_then(|d| {
                    d.values
                        .iter()
                        .find(|v| v.value == entry.value)
                        .map(|v| v.name.to_owned())
                })
            } else {
                None
            };
            let status = tag_status
                .get(&entry.tag)
                .copied()
                .unwrap_or(RawFieldStatus::Ok);
            RawParsedField {
                tag: entry.tag,
                name,
                value: entry.value.clone(),
                enum_label,
                auto_generated: entry.auto != AutoKind::None,
                status,
            }
        })
        .collect()
}

fn build_wire_preview(
    dialect: Dialect,
    sender: &str,
    target: &str,
    msg_type: Option<&str>,
    effective: &[EffectiveField],
) -> String {
    let mut parts = vec![
        format!("8={}", dialect.begin_string()),
        "9=<len>".into(),
        format!("35={}", msg_type.unwrap_or("?")),
        format!(
            "49={}",
            if sender.is_empty() {
                "<sender>"
            } else {
                sender
            }
        ),
        format!(
            "56={}",
            if target.is_empty() {
                "<target>"
            } else {
                target
            }
        ),
        "34=<seq>".into(),
        "52=<now>".into(),
    ];
    for entry in effective {
        parts.push(format!("{}={}", entry.tag, entry.value));
    }
    parts.push("10=<chk>".into());
    parts.join(" | ")
}

fn suggest_delimiter(
    input: &str,
    options: &RawFixOptions,
    state: &ParseState,
) -> Option<RawDelimiter> {
    if state.has_syntax_error || state.token_count <= 1 {
        detect_delimiter(input, options.delimiter)
    } else {
        None
    }
}

fn format_tag_label(tag: u32, name: Option<&str>) -> String {
    name.map_or_else(|| format!("tag {tag}"), |n| format!("tag {tag} ({n})"))
}

fn field_status_for(severity: RawValidationSeverity) -> RawFieldStatus {
    match severity {
        RawValidationSeverity::Error => RawFieldStatus::Error,
        RawValidationSeverity::Warning | RawValidationSeverity::Info => RawFieldStatus::Warning,
    }
}

fn mark_status(map: &mut BTreeMap<u32, RawFieldStatus>, tag: u32, next: RawFieldStatus) {
    map.entry(tag)
        .and_modify(|existing| {
            if *existing != RawFieldStatus::Error {
                *existing = next;
            }
        })
        .or_insert(next);
}

fn push_issue(
    issues: &mut Vec<RawValidationIssue>,
    severity: RawValidationSeverity,
    tag: Option<u32>,
    field_name: Option<String>,
    message: impl Into<String>,
) {
    issues.push(RawValidationIssue {
        severity,
        tag,
        field_name,
        message: message.into(),
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn default_pipe_delimited_new_order_validates_and_builds() {
        let input = "35=D|11=RAW-1|21=1|55=AAPL|54=1|38=100|40=2|44=195.50|59=0|";
        let analysis = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            input,
            &RawFixOptions::default(),
        );
        assert!(analysis.can_send, "issues: {:?}", analysis.issues);
        assert_eq!(analysis.msg_type.as_deref(), Some("D"));
        assert_eq!(analysis.msg_name.as_deref(), Some("NewOrderSingle"));
        assert_eq!(analysis.error_count, 0);
        assert_eq!(analysis.warning_count, 0);
        assert!(
            analysis
                .fields
                .iter()
                .any(|f| f.tag == 60 && f.auto_generated)
        );

        let app = build_raw_application(
            Version::Fix44,
            "BUY",
            "SELL",
            input,
            &RawFixOptions::default(),
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        assert_eq!(app.kind, "D");
        assert!(app.fields.iter().any(|(t, v)| *t == 55 && v == "AAPL"));
        assert!(app.fields.iter().any(|(t, _)| *t == 60));
    }

    #[test]
    fn full_fix_log_strips_session_envelope_and_warns_on_version_mismatch() {
        let input = "8=FIX.4.2|9=150|35=D|49=OLD_BUY|56=OLD_SELL|34=99|52=20250101-10:00:00.000|11=ORD-9|21=1|55=MSFT|54=2|38=50|40=2|44=410.00|10=042|";
        let analysis = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            input,
            &RawFixOptions::default(),
        );
        assert!(analysis.can_send, "issues: {:?}", analysis.issues);
        assert!(analysis.stripped_tags.contains(&8));
        assert!(analysis.stripped_tags.contains(&9));
        assert!(analysis.stripped_tags.contains(&49));
        assert!(analysis.stripped_tags.contains(&56));
        assert!(analysis.stripped_tags.contains(&10));
        assert!(analysis.warning_count >= 1);
    }

    #[test]
    fn rejects_invalid_syntax_missing_required_bad_enum_and_limit_without_price() {
        let missing_eq = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            "35=D|55AAPL|54=1",
            &RawFixOptions::default(),
        );
        assert!(!missing_eq.can_send);
        assert!(
            missing_eq
                .issues
                .iter()
                .any(|i| i.message.contains("missing '='"))
        );

        let bad_order = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            "35=D|11=O1|55=AAPL|54=Z|38=0|40=2",
            &RawFixOptions::default(),
        );
        assert!(!bad_order.can_send);
        assert!(bad_order.issues.iter().any(|i| i.tag == Some(54)));
        assert!(bad_order.issues.iter().any(|i| i.tag == Some(38)));
        assert!(bad_order.issues.iter().any(|i| i.tag == Some(44)));

        // Skip dictionary validation downgrades dictionary errors to warnings for negative QA tests.
        let negative = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            "35=D|11=O1|55=AAPL|54=Z|38=0|40=2",
            &RawFixOptions {
                skip_dict_validation: true,
                ..RawFixOptions::default()
            },
        );
        assert!(negative.can_send);
        assert!(negative.warning_count >= 3);
    }

    #[test]
    fn supports_soh_semicolon_newline_custom_delimiters_and_auto_detect() {
        let soh_input = "35=D\x0111=SOH-1\x0121=1\x0155=AAPL\x0154=1\x0138=10\x0140=1\x01";
        let wrong = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            soh_input,
            &RawFixOptions::default(),
        );
        assert!(!wrong.can_send);
        assert_eq!(wrong.suggested_delimiter, Some(RawDelimiter::Soh));

        let ok = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            soh_input,
            &RawFixOptions {
                delimiter: RawDelimiter::Soh,
                ..RawFixOptions::default()
            },
        );
        assert!(ok.can_send, "issues: {:?}", ok.issues);

        let custom = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            "35=D~11=C1~21=1~55=NVDA~54=1~38=25~40=1",
            &RawFixOptions {
                delimiter: RawDelimiter::Custom,
                custom_delimiter: "~".into(),
                ..RawFixOptions::default()
            },
        );
        assert!(custom.can_send, "issues: {:?}", custom.issues);
    }

    #[test]
    fn repeating_groups_allowed_while_duplicate_top_level_tags_fail() {
        let with_parties =
            "35=D|11=P1|55=AAPL|54=1|38=100|40=1|453=2|448=A|447=D|452=1|448=B|447=D|452=3";
        let ok = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            with_parties,
            &RawFixOptions::default(),
        );
        assert!(ok.can_send, "issues: {:?}", ok.issues);

        let dup = "35=D|11=P2|55=AAPL|55=MSFT|54=1|38=100|40=1";
        let bad = analyze_raw_fix(
            Version::Fix44,
            "BUY",
            "SELL",
            dup,
            &RawFixOptions::default(),
        );
        assert!(!bad.can_send);
        assert!(bad.issues.iter().any(|i| i.message.contains("Duplicate")));
    }

    #[test]
    fn auto_cl_ord_id_replaces_or_inserts_fresh_id() {
        let input = "35=D|55=AAPL|54=1|38=100|40=1";
        let opts = RawFixOptions {
            auto_cl_ord_id: true,
            ..RawFixOptions::default()
        };
        let analysis = analyze_raw_fix(Version::Fix44, "BUY", "SELL", input, &opts);
        assert!(analysis.can_send, "issues: {:?}", analysis.issues);
        let a1 = build_raw_application(
            Version::Fix44,
            "BUY",
            "SELL",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        let a2 = build_raw_application(
            Version::Fix44,
            "BUY",
            "SELL",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        let id1 = &a1.fields.iter().find(|(t, _)| *t == 11).unwrap().1;
        let id2 = &a2.fields.iter().find(|(t, _)| *t == 11).unwrap().1;
        assert_ne!(id1, id2);
    }

    #[test]
    fn builtin_samples_validate_cleanly_across_all_fix_versions() {
        for version in Version::ALL {
            for &(kind, _) in RAW_SAMPLES {
                let sample = sample_raw_fix(version, kind);
                let analysis =
                    analyze_raw_fix(version, "BUY", "SELL", &sample, &RawFixOptions::default());
                assert!(
                    analysis.can_send && analysis.warning_count == 0,
                    "sample {kind} failed in {version:?}: {:?}",
                    analysis.issues
                );
            }
        }
    }

    #[test]
    fn auto_exec_id_and_auto_order_id_generate_unique_ids_and_warn_on_37() {
        let input = "35=8|11=O1|150=0|39=0|55=AAPL|54=1|38=100|151=100|14=0|6=0";
        let missing = analyze_raw_fix(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            input,
            &RawFixOptions::default(),
        );
        assert!(!missing.can_send);
        assert!(
            missing
                .issues
                .iter()
                .any(|i| i.message.contains("Fresh 17"))
        );
        assert!(
            missing
                .issues
                .iter()
                .any(|i| i.message.contains("Fresh 37"))
        );

        let opts = RawFixOptions {
            auto_exec_id: true,
            auto_order_id: true,
            ..RawFixOptions::default()
        };
        let analysis = analyze_raw_fix(Version::Fix44, "BROKER", "CLIENT", input, &opts);
        assert!(analysis.can_send, "issues: {:?}", analysis.issues);
        assert!(
            analysis
                .issues
                .iter()
                .any(|i| { i.severity == RawValidationSeverity::Info && i.tag == Some(37) })
        );
        let a1 = build_raw_application(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        let a2 = build_raw_application(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        let ex1 = &a1.fields.iter().find(|(t, _)| *t == 17).unwrap().1;
        let ex2 = &a2.fields.iter().find(|(t, _)| *t == 17).unwrap().1;
        let ord1 = &a1.fields.iter().find(|(t, _)| *t == 37).unwrap().1;
        let ord2 = &a2.fields.iter().find(|(t, _)| *t == 37).unwrap().1;
        assert_ne!(ex1, ex2);
        assert_ne!(ord1, ord2);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn custom_auto_tags_and_inline_placeholders_expand_cleanly() {
        fn val(app: &Application, tag_num: u32) -> &str {
            app.fields
                .iter()
                .find(|(t, _)| *t == tag_num)
                .map(|(_, v)| v.as_str())
                .unwrap()
        }
        let input = "35=8|37=ORD-1|17={{EXEC_ID}}|11=QA-{{SEQ}}|150=0|39=0|55=AAPL|54=1|38=100|151=100|14=0|6=0|75={{TODAY}}|60={{NOW}}|9002={{ID:CUSTOM-}}";
        let opts = RawFixOptions {
            auto_tags: "9001".into(),
            auto_transact_time: false,
            ..RawFixOptions::default()
        };
        let preview = analyze_raw_fix(Version::Fix44, "BROKER", "CLIENT", input, &opts);
        assert!(preview.can_send, "issues: {:?}", preview.issues);
        assert!(
            preview
                .fields
                .iter()
                .any(|f| f.tag == 17 && f.auto_generated)
        );
        assert!(
            preview
                .fields
                .iter()
                .any(|f| f.tag == 9001 && f.auto_generated)
        );

        let a1 = build_raw_application(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        let a2 = build_raw_application(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            input,
            &opts,
            UtcMillis(1_700_000_000_000),
        )
        .unwrap();
        assert_ne!(val(&a1, 17), val(&a2, 17));
        assert_ne!(val(&a1, 11), val(&a2, 11));
        assert_ne!(val(&a1, 9001), val(&a2, 9001));
        assert!(val(&a1, 9002).starts_with("CUSTOM-"));
        assert_eq!(val(&a1, 75).len(), 8);
        assert!(val(&a1, 60).contains('-'));

        let bad_token = analyze_raw_fix(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            "35=D|11={{BOGUS}}|55=AAPL|54=1|38=10|40=1",
            &RawFixOptions::default(),
        );
        assert!(!bad_token.can_send);
        assert!(
            bad_token
                .issues
                .iter()
                .any(|i| i.message.contains("Unknown placeholder"))
        );

        let bad_custom_tag = analyze_raw_fix(
            Version::Fix44,
            "BROKER",
            "CLIENT",
            "35=D|11=O1|55=AAPL|54=1|38=10|40=1",
            &RawFixOptions {
                auto_tags: "35,abc".into(),
                ..RawFixOptions::default()
            },
        );
        assert!(!bad_custom_tag.can_send);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn raw_reply_from_wire_builds_valid_replies_for_new_replace_cancel_and_status() {
        for version in [Version::Fix42, Version::Fix44] {
            for (kind, extra, expected_et) in [
                (
                    "D",
                    &[
                        (11, "C1"),
                        (55, "AAPL"),
                        (54, "1"),
                        (38, "100"),
                        (40, "2"),
                        (44, "10.50"),
                    ][..],
                    "150=0",
                ),
                (
                    "G",
                    &[
                        (11, "C2"),
                        (41, "C1"),
                        (37, "O1"),
                        (55, "AAPL"),
                        (54, "1"),
                        (38, "120"),
                        (40, "2"),
                        (44, "11.00"),
                    ][..],
                    "150=5",
                ),
                (
                    "F",
                    &[
                        (11, "C3"),
                        (41, "C2"),
                        (37, "O1"),
                        (55, "AAPL"),
                        (54, "1"),
                        (38, "120"),
                    ][..],
                    "150=4",
                ),
                (
                    "H",
                    &[(11, "C2"), (37, "O1"), (55, "AAPL"), (54, "1"), (38, "120")][..],
                    if version == Version::Fix42 {
                        "150=0"
                    } else {
                        "150=I"
                    },
                ),
            ] {
                let mut enc = Encoder::new(1024);
                let mut body = enc.start(kind.as_bytes());
                body.field(49, b"BUY");
                body.field(56, b"SELL");
                body.field(34, b"1");
                body.field(52, b"20260101-00:00:00.000");
                for (t, v) in extra {
                    body.field(*t, v.as_bytes());
                }
                let wire = body.finish(version.begin_string().as_bytes()).unwrap();
                let reply = raw_reply_from_wire(version, wire, RawDelimiter::Pipe, "");
                assert!(reply.contains(expected_et), "{version:?} {kind}: {reply}");
                let check =
                    analyze_raw_fix(version, "SELL", "BUY", &reply, &RawFixOptions::default());
                assert!(
                    check.can_send,
                    "{version:?} {kind} reply invalid: {:?}",
                    check.issues
                );
            }
        }
    }
}
