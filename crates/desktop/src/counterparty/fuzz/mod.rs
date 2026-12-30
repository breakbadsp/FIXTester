//! OMS Negative, Garbage & Fuzzing Suite (`FIX Conformance`).
//!
//! Sends deterministic negative test cases across 6 FIX layers plus a seeded random fuzzer
//! against a target OMS (as either Client/Initiator or Venue/Acceptor), and verifies via
//! reconnect + `TestRequest`/`Heartbeat` liveness probes (and optional valid Canary order)
//! that **nothing breaks the OMS**.

mod catalog;
mod corpus;
pub(crate) mod drive;
mod generator;
#[cfg(test)]
mod tests;

pub use drive::{CaseResult, HealthSummary, Line, Report};

use crate::counterparty::session_faults::{Secret, Side};
use crate::store::{SavedProfile, Store};
use crate::{Result, invalid};
use fix_dict::Version;
use fix_session::Role;
use serde::{Deserialize, Serialize};

/// The categories of negative & fuzz testing FIXTester can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Raw non-FIX bytes, bad BodyLength/CheckSum, truncation, SOH/NUL corruption, oversized frames.
    WireFraming,
    /// Missing/unknown MsgType, bad CompIDs, invalid SendingTime/SeqNum, duplicate header tags, bad admin msgs.
    SessionHeader,
    /// Per-message & per-tag invalid quantities, prices, enums, dates, oversized strings, injections.
    FieldTypes,
    /// Omitted required fields, duplicate conflicting top-level tags, unknown custom tags, cross-message tags.
    RequiredDuplicate,
    /// Mismatched repeating-group counts (0, -1, 999999), missing delimiters, out-of-order & nested corruption.
    RepeatingGroups,
    /// Cross-tag contradictions (Limit w/o Price, MinQty > Qty) and order/execution state-machine chaos.
    SemanticState,
    /// Seeded random FIX message/tag/value/wire fuzzer.
    RandomFuzz,
}

impl Category {
    pub const ALL: [Self; 7] = [
        Self::WireFraming,
        Self::SessionHeader,
        Self::FieldTypes,
        Self::RequiredDuplicate,
        Self::RepeatingGroups,
        Self::SemanticState,
        Self::RandomFuzz,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::WireFraming => "Wire & framing garbage",
            Self::SessionHeader => "Session, header & trailer abuse",
            Self::FieldTypes => "Tag types, boundaries & injections",
            Self::RequiredDuplicate => "Missing required, duplicate & unknown tags",
            Self::RepeatingGroups => "Repeating group corruption",
            Self::SemanticState => "Semantic & state-machine chaos",
            Self::RandomFuzz => "Seeded random fuzzer",
        }
    }

    pub const fn summary(self) -> &'static str {
        match self {
            Self::WireFraming => {
                "Random bytes, bad BodyLength/CheckSum, truncations, SOH/NUL/UTF-8 corruption, oversized frames"
            }
            Self::SessionHeader => {
                "Bad MsgType/CompID/SeqNum/SendingTime, duplicate header tags, malformed admin messages"
            }
            Self::FieldTypes => {
                "Negative/NaN/overflow qty & price, invalid enums, impossible dates, 4KB strings & injections"
            }
            Self::RequiredDuplicate => {
                "Omitted required fields, duplicate conflicting tags, undefined custom tags, wrong-message tags"
            }
            Self::RepeatingGroups => {
                "Count mismatches (0, -1, 999999), missing delimiters, shuffled entries, nested group corruption"
            }
            Self::SemanticState => {
                "Limit without price, MinQty>OrderQty, duplicate ClOrdID, bad Replace/Cancel, overfills, 150/39 clashes"
            }
            Self::RandomFuzz => {
                "Reproducible seeded PRNG combining template mutation, tag soup, group chaos & byte fuzzing"
            }
        }
    }

    /// True if cases in this category intentionally corrupt framing or session state and commonly drop TCP.
    pub const fn disruptive(self) -> bool {
        matches!(self, Self::WireFraming | Self::SessionHeader)
    }

    pub fn spec(self) -> CategorySpec {
        CategorySpec {
            category: self,
            title: self.title(),
            summary: self.summary(),
            disruptive: self.disruptive(),
        }
    }

    pub fn catalogue() -> Vec<CategorySpec> {
        Self::ALL.into_iter().map(Self::spec).collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CategorySpec {
    pub category: Category,
    pub title: &'static str,
    pub summary: &'static str,
    pub disruptive: bool,
}

/// 1-click QA presets for easy setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// High-signal subset across application categories + 20 seeded random cases (non-disruptive).
    #[default]
    QuickSmoke,
    /// Full deterministic negative matrix across all non-disruptive + session categories + 50 random cases.
    FullMatrix,
    /// Everything including raw wire/framing garbage + 200 aggressive random fuzz cases.
    AggressiveFuzz,
    /// Operator-selected categories and counts.
    Custom,
}

impl Preset {
    pub const ALL: [Self; 4] = [
        Self::QuickSmoke,
        Self::FullMatrix,
        Self::AggressiveFuzz,
        Self::Custom,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::QuickSmoke => "Quick smoke (safe)",
            Self::FullMatrix => "Full negative matrix",
            Self::AggressiveFuzz => "Aggressive garbage & fuzz",
            Self::Custom => "Custom",
        }
    }
}

/// Mutation strategies for the seeded random fuzzer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FuzzStrategy {
    /// Mutate a valid FIX message template with hostile tag values, deletions, and duplicates.
    TemplateMutate,
    /// Valid FIX envelope filled with random standard + custom tags and hostile values.
    TagSoup,
    /// Randomized repeating-group counts, missing delimiters, shuffled and nested entries.
    GroupChaos,
    /// Byte/bit-level wire corruption (SOH, NUL, lengths, checksums, truncation).
    WireCorrupt,
}

impl FuzzStrategy {
    pub const ALL: [Self; 4] = [
        Self::TemplateMutate,
        Self::TagSoup,
        Self::GroupChaos,
        Self::WireCorrupt,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::TemplateMutate => "Template mutation",
            Self::TagSoup => "Random tag soup",
            Self::GroupChaos => "Repeating-group chaos",
            Self::WireCorrupt => "Wire/byte corruption",
        }
    }
}

/// Outcome of a single negative/fuzz case from the OMS-survival perspective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// OMS rejected, ignored safely, or cleanly disconnected and passed the liveness health probe.
    Pass,
    /// OMS stayed alive, but accepted or failed to reject a blatantly invalid application message.
    Warning,
    /// OMS crashed, refused reconnect, failed the liveness probe, returned garbled FIX, or failed canary order.
    Fail,
    /// Case was skipped (wrong side, halted early, or stopped by operator).
    Skipped,
}

/// How the wire bytes of a case are transmitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireMode {
    /// Send a single well-formed FIX frame whose `8/9/34/52/49/56/10` are stamped dynamically at send time.
    /// `raw_body_fields` contains `(tag, value)` pairs (or raw `k=v` entries when `raw_entries` is used).
    Framed {
        msg_type: String,
        fields: Vec<(u32, String)>,
        /// Optional header overrides: `(tag, value)` replaces/duplicates standard header tag.
        header_overrides: Vec<(u32, Option<String>)>,
        /// Extra raw `key=val` fragments appended verbatim before checksum (for bad tags like `-1=x` or `ABC=1`).
        raw_fragments: Vec<String>,
        /// If true, consume a sequence number (`34`).
        advance_seq: bool,
    },
    /// Send arbitrary raw byte chunks (for wire/framing garbage, bad lengths/checksums, splits, NULs, truncations).
    RawChunks {
        chunks: Vec<Vec<u8>>,
        /// Whether the sequence number should advance if a frame inside used the current seq.
        advance_seq: bool,
    },
}

/// One generated or cataloged test case ready for preview or execution.
#[derive(Debug, Clone)]
pub struct TestCase {
    pub id: String,
    pub index: usize,
    pub category: Category,
    pub title: String,
    pub detail: String,
    pub msg_type: String,
    pub disruptive: bool,
    /// True when the case sends a blatantly invalid application order/execution that a strict OMS should reject.
    pub flag_if_accepted: bool,
    /// Seed & random case index if generated by the random fuzzer.
    pub random_case: Option<usize>,
    pub wire: WireMode,
}

/// Operator configuration from Desktop or Web UI.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Config {
    pub profile: i64,
    #[serde(default)]
    pub preset: Preset,
    /// Categories to execute. Empty falls back to the preset's categories.
    #[serde(default)]
    pub categories: Vec<Category>,
    /// Allow disruptive wire/framing and session-dropping faults.
    #[serde(default = "default_true")]
    pub allow_disruptive: bool,
    /// Optional comma-separated MsgTypes to target (e.g. "D,G,F,8"). Empty means all applicable to the side.
    #[serde(default)]
    pub msg_types: String,
    /// Number of seeded random cases to generate when `RandomFuzz` is enabled (0..=1000).
    #[serde(default = "default_random_count")]
    pub random_count: usize,
    /// Random fuzzing strategies to use. Empty uses all enabled strategies (respecting `allow_disruptive`).
    #[serde(default)]
    pub strategies: Vec<FuzzStrategy>,
    /// 64-bit seed for reproducible random fuzzing. `None` or `0` generates a fresh seed at run time.
    #[serde(default)]
    pub seed: Option<u64>,
    /// Optional single case index (1-based) to replay in isolation from the previewed plan.
    #[serde(default)]
    pub replay_case: Option<usize>,
    /// Optional comma-separated custom tags to fuzz (e.g. "9001, 5002").
    #[serde(default)]
    pub custom_tags: String,
    /// Optional comma-separated custom hostile values to include (e.g. "BAD_ACCT, ???").
    #[serde(default)]
    pub custom_values: String,
    /// Symbol to use for base order templates (default "AAPL").
    #[serde(default = "default_symbol")]
    pub symbol: String,
    /// Account (tag 1) to use for base order templates (optional).
    #[serde(default)]
    pub account: String,
    /// Run a TestRequest/Heartbeat liveness probe after every N cases (1..=500).
    #[serde(default = "default_probe_every")]
    pub probe_every: usize,
    /// Pacing pause between cases in milliseconds (0..=5000).
    #[serde(default = "default_pace_ms")]
    pub pace_ms: u64,
    /// Wait for replies / liveness probe deadline in milliseconds (100..=60000).
    #[serde(default = "default_reply_ms")]
    pub reply_ms: u64,
    /// Wait for peer reconnect on Venue/Acceptor side in milliseconds (1000..=600000).
    #[serde(default = "default_connect_ms")]
    pub connect_ms: u64,
    /// First MsgSeqNum to send.
    #[serde(default = "default_first_seq")]
    pub first_seq: u64,
    /// Send one clean valid NewOrderSingle at the end (Client side) to prove the OMS still processes orders.
    #[serde(default = "default_true")]
    pub canary_order: bool,
    /// Stop immediately on the first Fail (OMS crash / liveness failure).
    #[serde(default = "default_true")]
    pub stop_on_fail: bool,
    /// Logon credentials if required on Client side.
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: Secret,
    /// Target signature from preview to confirm profile hasn't changed.
    #[serde(default)]
    pub target: String,
}

const fn default_true() -> bool {
    true
}
const fn default_random_count() -> usize {
    25
}
fn default_symbol() -> String {
    "AAPL".into()
}
const fn default_probe_every() -> usize {
    10
}
const fn default_pace_ms() -> u64 {
    20
}
const fn default_reply_ms() -> u64 {
    3_000
}
const fn default_connect_ms() -> u64 {
    30_000
}
const fn default_first_seq() -> u64 {
    1
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: 0,
            preset: Preset::QuickSmoke,
            categories: Vec::new(),
            allow_disruptive: true,
            msg_types: String::new(),
            random_count: default_random_count(),
            strategies: Vec::new(),
            seed: None,
            replay_case: None,
            custom_tags: String::new(),
            custom_values: String::new(),
            symbol: default_symbol(),
            account: String::new(),
            probe_every: default_probe_every(),
            pace_ms: default_pace_ms(),
            reply_ms: default_reply_ms(),
            connect_ms: default_connect_ms(),
            first_seq: default_first_seq(),
            canary_order: true,
            stop_on_fail: true,
            username: String::new(),
            password: Secret::default(),
            target: String::new(),
        }
    }
}

/// Resolved, validated execution plan (free of I/O).
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct Options {
    pub side: Side,
    pub version: Version,
    pub sender: String,
    pub target: String,
    pub heartbeat: u64,
    pub symbol: String,
    pub account: String,
    pub seed: u64,
    pub probe_every: usize,
    pub pace_ms: u64,
    pub reply_ms: u64,
    pub connect_ms: u64,
    pub first_seq: u64,
    pub canary_order: bool,
    pub stop_on_fail: bool,
    pub allow_disruptive: bool,
    pub credentials: Option<(String, Secret)>,
    pub custom_tags: Vec<u32>,
    pub custom_values: Vec<String>,
    pub msg_types: Vec<String>,
    pub categories: Vec<Category>,
    pub strategies: Vec<FuzzStrategy>,
    pub random_count: usize,
    pub replay_case: Option<usize>,
    pub quick_subset: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewCase {
    pub index: usize,
    pub id: String,
    pub category: Category,
    pub title: String,
    pub msg_type: String,
    pub disruptive: bool,
    pub sample: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub target: String,
    pub side: Side,
    pub seed: u64,
    pub total_cases: usize,
    pub disruptive_cases: usize,
    pub category_counts: Vec<(String, usize)>,
    pub sample_cases: Vec<PreviewCase>,
}

impl Config {
    /// Resolves and validates configuration against a saved profile.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn options(&self, saved: &SavedProfile) -> Result<Options> {
        if !(100..=60_000).contains(&self.reply_ms) {
            return Err(invalid("Use a deadline of 100 to 60000 ms."));
        }
        if !(1_000..=600_000).contains(&self.connect_ms) {
            return Err(invalid("Wait 1000 to 600000 ms for peer reconnect."));
        }
        if !(1..=1_000_000_000).contains(&self.first_seq) {
            return Err(invalid("Use a first MsgSeqNum of 1 to 1000000000."));
        }
        if self.random_count > 1_000 {
            return Err(invalid("Random fuzz case count must be 0 to 1000."));
        }
        if !(1..=500).contains(&self.probe_every) {
            return Err(invalid("Liveness probe interval must be 1 to 500 cases."));
        }
        if self.pace_ms > 5_000 {
            return Err(invalid("Pacing delay must be 0 to 5000 ms."));
        }
        let p = &saved.profile;
        let username = self.username.trim();
        for text in [username, &self.password.0] {
            if text.len() > 128 || !text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
                return Err(invalid("Enter credentials in printable ASCII."));
            }
        }
        if username.is_empty() != self.password.0.is_empty() {
            return Err(invalid("Enter both the username and the password."));
        }
        if !username.is_empty() && p.version == Version::Fix42 {
            return Err(invalid("FIX.4.2 has no Username (553) and Password (554)."));
        }

        let custom_tags = parse_custom_tags(&self.custom_tags)?;
        let custom_values: Vec<String> = self
            .custom_values
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect();
        let msg_types: Vec<String> = self
            .msg_types
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect();

        let (mut categories, mut random_count, mut allow_disruptive, quick_subset) =
            match self.preset {
                Preset::QuickSmoke => (
                    vec![
                        Category::FieldTypes,
                        Category::RequiredDuplicate,
                        Category::RepeatingGroups,
                        Category::SemanticState,
                        Category::RandomFuzz,
                    ],
                    self.random_count.clamp(10, 50),
                    false,
                    true,
                ),
                Preset::FullMatrix => (
                    vec![
                        Category::SessionHeader,
                        Category::FieldTypes,
                        Category::RequiredDuplicate,
                        Category::RepeatingGroups,
                        Category::SemanticState,
                        Category::RandomFuzz,
                    ],
                    self.random_count.max(30),
                    self.allow_disruptive,
                    false,
                ),
                Preset::AggressiveFuzz => (
                    Category::ALL.to_vec(),
                    self.random_count.max(100),
                    true,
                    false,
                ),
                Preset::Custom => (
                    if self.categories.is_empty() {
                        Category::ALL.to_vec()
                    } else {
                        self.categories.clone()
                    },
                    self.random_count,
                    self.allow_disruptive,
                    false,
                ),
            };

        if !allow_disruptive {
            categories.retain(|c| !c.disruptive());
        }
        if categories.is_empty() {
            return Err(invalid(
                "Select at least one category (or allow disruptive tests).",
            ));
        }
        if !categories.contains(&Category::RandomFuzz) {
            random_count = 0;
        }
        let mut strategies = if self.strategies.is_empty() {
            FuzzStrategy::ALL.to_vec()
        } else {
            self.strategies.clone()
        };
        if !allow_disruptive {
            strategies.retain(|s| *s != FuzzStrategy::WireCorrupt);
        }
        if strategies.is_empty() {
            strategies.push(FuzzStrategy::TemplateMutate);
        }

        // If user explicitly passed `allow_disruptive = false` in Custom, honor it.
        if self.preset == Preset::Custom {
            allow_disruptive = self.allow_disruptive;
        }

        let symbol = if self.symbol.trim().is_empty() {
            "AAPL".into()
        } else {
            self.symbol.trim().to_owned()
        };
        let seed = self.seed.filter(|s| *s != 0).unwrap_or_else(fresh_seed);

        Ok(Options {
            side: match p.role {
                Role::Initiator => Side::Client,
                Role::Acceptor => Side::Venue,
            },
            version: p.version,
            sender: p.sender.clone(),
            target: p.target.clone(),
            heartbeat: p.heartbeat.into(),
            symbol,
            account: self.account.trim().to_owned(),
            seed,
            probe_every: self.probe_every,
            pace_ms: self.pace_ms,
            reply_ms: self.reply_ms,
            connect_ms: self.connect_ms,
            first_seq: self.first_seq,
            canary_order: self.canary_order,
            stop_on_fail: self.stop_on_fail,
            allow_disruptive,
            credentials: (!username.is_empty())
                .then(|| (username.to_owned(), self.password.clone())),
            custom_tags,
            custom_values,
            msg_types,
            categories,
            strategies,
            random_count,
            replay_case: self.replay_case,
            quick_subset,
        })
    }
}

fn parse_custom_tags(raw: &str) -> Result<Vec<u32>> {
    let mut tags = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let tag = item.parse::<u32>().ok().filter(|t| *t > 0).ok_or_else(|| {
            invalid(format!(
                "Invalid custom tag '{item}'. Use positive numbers like 9001, 5002."
            ))
        })?;
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    Ok(tags)
}

fn fresh_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15, |d| {
            u64::try_from(d.as_nanos()).unwrap_or(d.as_secs())
        });
    // Mix with SplitMix64 finalizer so consecutive calls never collide.
    let mut z = nanos.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let mixed = z ^ (z >> 31);
    if mixed == 0 { 1 } else { mixed }
}

/// Builds the full ordered list of test cases for `options`.
pub(crate) fn build_plan(options: &Options) -> Result<Vec<TestCase>> {
    let mut cases = catalog::build_cases(options);
    if options.categories.contains(&Category::RandomFuzz) && options.random_count > 0 {
        let start = cases.len();
        cases.extend(generator::generate_random_cases(options, start));
    }
    // Re-index 1..=N sequentially.
    for (idx, case) in cases.iter_mut().enumerate() {
        case.index = idx + 1;
    }
    if let Some(one) = options.replay_case {
        if one == 0 || one > cases.len() {
            return Err(invalid(format!(
                "Replay case #{one} is out of range (plan has {} cases).",
                cases.len()
            )));
        }
        return Ok(vec![cases.swap_remove(one - 1)]);
    }
    if cases.is_empty() {
        return Err(invalid(
            "No test cases match these filters. Broaden the categories or MsgTypes.",
        ));
    }
    Ok(cases)
}

pub(crate) fn target_line(_store: &Store, saved: &SavedProfile, side: Side) -> String {
    let p = &saved.profile;
    let role = match side {
        Side::Client => format!("Client -> {}", p.address),
        Side::Venue => format!("Venue on {}", p.address),
    };
    format!(
        "#{} · {} · {} · {} -> {} · {role}",
        saved.id,
        p.name,
        p.version.begin_string(),
        p.sender,
        p.target
    )
}

/// Formats bytes safely for UI previews and transcripts: SOH -> `|`, control/non-ASCII -> `\xNN`.
pub(crate) fn format_wire_safe(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().min(512));
    let limit = 400;
    for &b in bytes.iter().take(limit) {
        match b {
            0x01 => out.push('|'),
            0x20..=0x7E => out.push(char::from(b)),
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\x{other:02X}");
            }
        }
    }
    if bytes.len() > limit {
        use std::fmt::Write as _;
        let _ = write!(out, " ... (+{} bytes)", bytes.len() - limit);
    }
    out
}

/// Renders a human-readable preview of a case's wire payload using the configured CompIDs/version.
pub(crate) fn sample_wire(options: &Options, case: &TestCase) -> String {
    let bytes = drive::materialize_case(options, case, options.first_seq, 0);
    let combined: Vec<u8> = bytes.into_iter().flatten().collect();
    format_wire_safe(&combined)
}

/// Generates a non-destructive preview of the planned negative/fuzz run.
pub(crate) fn preview(store: &Store, saved: &SavedProfile, config: &Config) -> Result<Preview> {
    let options = config.options(saved)?;
    let cases = build_plan(&options)?;
    let disruptive_cases = cases.iter().filter(|c| c.disruptive).count();
    let mut category_counts = Vec::new();
    for cat in Category::ALL {
        let count = cases.iter().filter(|c| c.category == cat).count();
        if count > 0 {
            category_counts.push((cat.title().to_owned(), count));
        }
    }
    let sample_cases = cases
        .iter()
        .take(18)
        .map(|case| PreviewCase {
            index: case.index,
            id: case.id.clone(),
            category: case.category,
            title: case.title.clone(),
            msg_type: case.msg_type.clone(),
            disruptive: case.disruptive,
            sample: sample_wire(&options, case),
        })
        .collect();
    Ok(Preview {
        target: target_line(store, saved, options.side),
        side: options.side,
        seed: options.seed,
        total_cases: cases.len(),
        disruptive_cases,
        category_counts,
        sample_cases,
    })
}
