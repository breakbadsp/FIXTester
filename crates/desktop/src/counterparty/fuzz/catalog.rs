//! Deterministic negative test catalog across all 6 structured FIX layers.

use super::corpus::{self, long_string};
use super::{Category, Options, TestCase, WireMode};
use crate::counterparty::session_faults::Side;
use fix_dict::Version;
use std::fmt::Write as _;

const SOH: u8 = 0x01;
const SAMPLE_TS: &str = "20260115-12:00:00.000";

/// Builds the deterministic negative test cases enabled by `options`.
pub(super) fn build_cases(options: &Options) -> Vec<TestCase> {
    let mut builder = Builder::new(options);
    for cat in [
        Category::WireFraming,
        Category::SessionHeader,
        Category::FieldTypes,
        Category::RequiredDuplicate,
        Category::RepeatingGroups,
        Category::SemanticState,
    ] {
        if !options.categories.contains(&cat) {
            continue;
        }
        if cat.disruptive() && !options.allow_disruptive {
            continue;
        }
        match cat {
            Category::WireFraming => builder.add_wire_framing(),
            Category::SessionHeader => builder.add_session_header(),
            Category::FieldTypes => builder.add_field_types(),
            Category::RequiredDuplicate => builder.add_required_duplicate(),
            Category::RepeatingGroups => builder.add_repeating_groups(),
            Category::SemanticState => builder.add_semantic_state(),
            Category::RandomFuzz => {}
        }
    }
    builder.finish()
}

struct Entry {
    quick: bool,
    case: TestCase,
}

struct CaseMeta {
    quick: bool,
    id: String,
    title: String,
    detail: String,
}

impl CaseMeta {
    fn new(
        quick: bool,
        id: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            quick,
            id: id.into(),
            title: title.into(),
            detail: detail.into(),
        }
    }
}

struct Builder<'a> {
    options: &'a Options,
    entries: Vec<Entry>,
    seq: u32,
}

impl<'a> Builder<'a> {
    const fn new(options: &'a Options) -> Self {
        Self {
            options,
            entries: Vec::new(),
            seq: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.seq = self.seq.saturating_add(1);
        format!("{prefix}-{:04}", self.seq)
    }

    fn alt_symbol(&self) -> &'static str {
        if self.options.symbol == "MSFT" {
            "GOOG"
        } else {
            "MSFT"
        }
    }

    fn push(&mut self, quick: bool, case: TestCase) {
        self.entries.push(Entry { quick, case });
    }

    fn push_framed(
        &mut self,
        category: Category,
        msg_type: &str,
        meta: CaseMeta,
        fields: Vec<(u32, String)>,
        flag_if_accepted: bool,
    ) {
        self.push(
            meta.quick,
            TestCase {
                id: meta.id,
                index: 0,
                category,
                title: meta.title,
                detail: meta.detail,
                msg_type: msg_type.to_owned(),
                disruptive: category.disruptive(),
                flag_if_accepted,
                random_case: None,
                wire: WireMode::Framed {
                    msg_type: msg_type.to_owned(),
                    fields,
                    header_overrides: Vec::new(),
                    raw_fragments: Vec::new(),
                    advance_seq: true,
                },
            },
        );
    }

    fn push_raw(&mut self, meta: CaseMeta, chunks: Vec<Vec<u8>>) {
        self.push(
            meta.quick,
            TestCase {
                id: meta.id,
                index: 0,
                category: Category::WireFraming,
                title: meta.title,
                detail: meta.detail,
                msg_type: "RAW".to_owned(),
                disruptive: true,
                flag_if_accepted: false,
                random_case: None,
                wire: WireMode::RawChunks {
                    chunks,
                    advance_seq: false,
                },
            },
        );
    }

    fn finish(self) -> Vec<TestCase> {
        let filtered: Vec<Entry> = self
            .entries
            .into_iter()
            .filter(|e| self.options.allow_disruptive || !e.case.disruptive)
            .filter(|e| matches_msg_type(self.options, &e.case))
            .collect();

        let mut selected = if self.options.quick_subset {
            select_quick(&filtered)
        } else {
            filtered.into_iter().map(|e| e.case).collect()
        };

        for (idx, case) in selected.iter_mut().enumerate() {
            case.index = idx + 1;
        }
        selected
    }
}

fn matches_msg_type(options: &Options, case: &TestCase) -> bool {
    if options.msg_types.is_empty() {
        return true;
    }
    if case.category == Category::WireFraming && options.msg_types.iter().any(|m| m == "RAW") {
        return true;
    }
    options.msg_types.iter().any(|m| m == &case.msg_type)
}

fn select_quick(entries: &[Entry]) -> Vec<TestCase> {
    let mut out = Vec::new();
    for cat in Category::ALL {
        let mut quick_hits = Vec::new();
        let mut fallback = Vec::new();
        for entry in entries {
            if entry.case.category != cat {
                continue;
            }
            if entry.quick {
                quick_hits.push(entry.case.clone());
            } else if fallback.len() < 5 {
                fallback.push(entry.case.clone());
            }
        }
        if quick_hits.is_empty() {
            out.extend(fallback);
        } else {
            out.extend(quick_hits);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Wire framing helpers & base FIX message templates
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ChecksumSpec<'a> {
    Valid,
    Custom(&'a str),
    Missing,
}

type TagValSpec<'a> = (u32, &'a str, &'a [(&'a str, &'a str, bool)]);
type GroupCase<'a> = (&'a str, &'a str, &'a str, Vec<(u32, String)>, bool);

fn fix_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

fn push_kv(buf: &mut Vec<u8>, tag: &str, val: &str) {
    buf.extend_from_slice(tag.as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(val.as_bytes());
    buf.push(SOH);
}

fn sample_hb_body(options: &Options) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    push_kv(&mut body, "35", "0");
    push_kv(&mut body, "49", &options.sender);
    push_kv(&mut body, "56", &options.target);
    push_kv(&mut body, "34", "1");
    push_kv(&mut body, "52", SAMPLE_TS);
    body
}

fn wrap_frame(
    begin: Option<&str>,
    body_len: Option<&str>,
    body: &[u8],
    cs: ChecksumSpec<'_>,
    trailing_soh: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 40);
    if let Some(begin_str) = begin {
        push_kv(&mut out, "8", begin_str);
    }
    let auto_len = body.len().to_string();
    push_kv(&mut out, "9", body_len.unwrap_or(&auto_len));
    out.extend_from_slice(body);
    match cs {
        ChecksumSpec::Valid => {
            let sum = fix_checksum(&out);
            let mut sum_str = String::with_capacity(3);
            let _ = write!(sum_str, "{sum:03}");
            out.extend_from_slice(b"10=");
            out.extend_from_slice(sum_str.as_bytes());
            if trailing_soh {
                out.push(SOH);
            }
        }
        ChecksumSpec::Custom(val) => {
            out.extend_from_slice(b"10=");
            out.extend_from_slice(val.as_bytes());
            if trailing_soh {
                out.push(SOH);
            }
        }
        ChecksumSpec::Missing => {}
    }
    out
}

fn set_tag(fields: &mut Vec<(u32, String)>, tag: u32, val: impl Into<String>) {
    let val = val.into();
    if let Some((_, existing)) = fields.iter_mut().find(|(t, _)| *t == tag) {
        *existing = val;
    } else {
        fields.push((tag, val));
    }
}

fn remove_tag(fields: &mut Vec<(u32, String)>, tag: u32) {
    fields.retain(|(t, _)| *t != tag);
}

impl Builder<'_> {
    fn base_new_order(&mut self) -> Vec<(u32, String)> {
        let mut fields = vec![(11, self.next_id("FZ-ORD"))];
        if self.options.version == Version::Fix42 {
            fields.push((21, "1".into()));
        }
        if !self.options.account.is_empty() {
            fields.push((1, self.options.account.clone()));
        }
        fields.extend([
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (60, SAMPLE_TS.into()),
            (38, "100".into()),
            (40, "2".into()),
            (44, "150.00".into()),
            (59, "0".into()),
        ]);
        fields
    }

    fn base_replace(&mut self) -> Vec<(u32, String)> {
        let mut fields = vec![(11, self.next_id("FZ-RPL")), (41, "FZ-ORIG-0001".into())];
        if self.options.version == Version::Fix42 {
            fields.push((21, "1".into()));
        }
        fields.extend([
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (60, SAMPLE_TS.into()),
            (38, "100".into()),
            (40, "2".into()),
            (44, "151.00".into()),
        ]);
        fields
    }

    fn base_cancel(&mut self) -> Vec<(u32, String)> {
        vec![
            (11, self.next_id("FZ-CXL")),
            (41, "FZ-ORIG-0001".into()),
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (60, SAMPLE_TS.into()),
            (38, "100".into()),
        ]
    }

    fn base_status(&mut self) -> Vec<(u32, String)> {
        vec![
            (11, self.next_id("FZ-STS")),
            (55, self.options.symbol.clone()),
            (54, "1".into()),
        ]
    }

    fn base_multileg(&mut self) -> Vec<(u32, String)> {
        vec![
            (11, self.next_id("FZ-MLG")),
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (60, SAMPLE_TS.into()),
            (38, "100".into()),
            (40, "2".into()),
            (44, "150.00".into()),
            (555, "1".into()),
            (600, self.options.symbol.clone()),
            (623, "1".into()),
            (624, "1".into()),
        ]
    }

    fn base_list(&mut self) -> Vec<(u32, String)> {
        vec![
            (66, self.next_id("FZ-LST")),
            (394, "1".into()),
            (68, "1".into()),
            (73, "1".into()),
            (11, self.next_id("FZ-LO")),
            (67, "1".into()),
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (38, "100".into()),
            (40, "2".into()),
            (44, "150.00".into()),
        ]
    }

    fn base_mass_cancel(&mut self) -> Vec<(u32, String)> {
        vec![
            (11, self.next_id("FZ-MCX")),
            (530, "1".into()),
            (55, self.options.symbol.clone()),
            (60, SAMPLE_TS.into()),
        ]
    }

    fn base_exec_report(&mut self) -> Vec<(u32, String)> {
        let mut fields = vec![
            (37, self.next_id("FZ-OID")),
            (11, self.next_id("FZ-CL")),
            (17, self.next_id("FZ-EXE")),
        ];
        if self.options.version == Version::Fix42 {
            fields.push((20, "0".into()));
        }
        fields.extend([
            (150, "0".into()),
            (39, "0".into()),
            (55, self.options.symbol.clone()),
            (54, "1".into()),
            (38, "100".into()),
            (44, "150.00".into()),
            (151, "100".into()),
            (14, "0".into()),
            (6, "0".into()),
            (60, SAMPLE_TS.into()),
        ]);
        fields
    }

    fn base_cancel_reject(&mut self) -> Vec<(u32, String)> {
        vec![
            (37, self.next_id("FZ-OID")),
            (11, self.next_id("FZ-CRJ")),
            (41, "FZ-ORIG-0001".into()),
            (39, "8".into()),
            (434, "1".into()),
            (102, "0".into()),
            (60, SAMPLE_TS.into()),
        ]
    }

    fn base_app_msg(&mut self) -> Vec<(u32, String)> {
        match self.options.side {
            Side::Client => self.base_new_order(),
            Side::Venue => self.base_exec_report(),
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Category::WireFraming
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_wire_framing(&mut self) {
        self.add_wf_raw_garbage();
        self.add_wf_truncations();
        self.add_wf_begin_string();
        self.add_wf_body_length();
        self.add_wf_checksum();
        self.add_wf_tag_syntax();
        self.add_wf_delimiters_and_stream();
    }

    fn add_wf_raw_garbage(&mut self) {
        self.push_raw(
            CaseMeta::new(
                true,
                "wf_raw_binary",
                "Raw binary garbage",
                "Arbitrary non-ASCII binary bytes with NUL and 0xFF",
            ),
            vec![vec![
                0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0xFF, 0xFE, 0x80, 0x81, 0x01, 0x7F, 0x99, 0xCA, 0xFE,
                0x00, 0x01,
            ]],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_raw_nuls",
                "All-NUL byte flood",
                "64 consecutive 0x00 bytes on the wire",
            ),
            vec![vec![0x00; 64]],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_raw_invalid_utf8",
                "Invalid UTF-8 byte sequence",
                "Overlong and truncated UTF-8 bytes outside FIX framing",
            ),
            vec![vec![
                0xFF, 0xFE, 0xC0, 0xAF, 0xE0, 0x80, 0xAF, 0xF5, 0x90, 0x80, 0x80, 0x01,
            ]],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_raw_http",
                "Non-FIX HTTP request",
                "Plaintext HTTP/1.1 request sent over FIX TCP socket",
            ),
            vec![b"GET / HTTP/1.1\r\nHost: oms\r\n\r\n".to_vec()],
        );
    }

    fn add_wf_truncations(&mut self) {
        let begin = self.options.version.begin_string();
        let body = sample_hb_body(self.options);
        let valid = wrap_frame(Some(begin), None, &body, ChecksumSpec::Valid, true);
        let mid = valid.len() / 2;
        let cs_cut = valid.len().saturating_sub(3);

        self.push_raw(
            CaseMeta::new(
                false,
                "wf_trunc_header",
                "Truncated mid-header",
                "Frame cut off inside BodyLength header",
            ),
            vec![format!("8={begin}\x019=6").into_bytes()],
        );
        self.push_raw(
            CaseMeta::new(
                true,
                "wf_trunc_body",
                "Truncated mid-body",
                "Valid 8= and 9= header followed by half the body",
            ),
            vec![valid[..mid].to_vec()],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_trunc_checksum",
                "Truncated mid-checksum",
                "Frame cut off inside trailing 10= checksum field",
            ),
            vec![valid[..cs_cut].to_vec()],
        );
    }

    fn add_wf_begin_string(&mut self) {
        let begin = self.options.version.begin_string();
        let body = sample_hb_body(self.options);

        self.push_raw(
            CaseMeta::new(
                false,
                "wf_missing_8",
                "Missing BeginString (8)",
                "Frame starts at 9= with no 8= BeginString tag",
            ),
            vec![wrap_frame(None, None, &body, ChecksumSpec::Valid, true)],
        );

        let mut reordered = Vec::with_capacity(body.len() + 40);
        push_kv(&mut reordered, "9", &body.len().to_string());
        push_kv(&mut reordered, "8", begin);
        reordered.extend_from_slice(&body);
        let sum = fix_checksum(&reordered);
        push_kv(&mut reordered, "10", &format!("{sum:03}"));
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_8_not_first",
                "BeginString (8) not first tag",
                "Tag 9= appears before tag 8= at start of frame",
            ),
            vec![reordered],
        );

        self.push_raw(
            CaseMeta::new(
                false,
                "wf_begin_fix99",
                "Wrong BeginString (FIX.9.9)",
                "Unsupported BeginString 8=FIX.9.9",
            ),
            vec![wrap_frame(
                Some("FIX.9.9"),
                None,
                &body,
                ChecksumSpec::Valid,
                true,
            )],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_begin_empty",
                "Empty BeginString (8=)",
                "Empty value for BeginString tag 8=",
            ),
            vec![wrap_frame(Some(""), None, &body, ChecksumSpec::Valid, true)],
        );
    }

    fn add_wf_body_length(&mut self) {
        let begin = self.options.version.begin_string();
        let body = sample_hb_body(self.options);
        let short_len = body.len().saturating_sub(15).to_string();
        let long_len = (body.len() + 200).to_string();

        let cases: &[(&str, &str, &str, &str, bool)] = &[
            (
                "wf_len_short",
                "BodyLength (9) too short",
                "Tag 9= under-reports body length",
                &short_len,
                false,
            ),
            (
                "wf_len_long",
                "BodyLength (9) too long",
                "Tag 9= over-reports body length by 200",
                &long_len,
                false,
            ),
            (
                "wf_len_zero",
                "BodyLength (9) zero",
                "Tag 9=0 on non-empty FIX body",
                "0",
                false,
            ),
            (
                "wf_len_neg",
                "BodyLength (9) negative",
                "Negative BodyLength 9=-10",
                "-10",
                false,
            ),
            (
                "wf_len_alpha",
                "BodyLength (9) non-numeric",
                "Alphabetic BodyLength 9=ABC",
                "ABC",
                false,
            ),
            (
                "wf_len_overflow",
                "BodyLength (9) 64-bit overflow",
                "BodyLength exceeds u64::MAX",
                "99999999999999999999",
                true,
            ),
        ];
        for &(id, title, detail, len_val, quick) in cases {
            self.push_raw(
                CaseMeta::new(quick, id, title, detail),
                vec![wrap_frame(
                    Some(begin),
                    Some(len_val),
                    &body,
                    ChecksumSpec::Valid,
                    true,
                )],
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn add_wf_checksum(&mut self) {
        let begin = self.options.version.begin_string();
        let body = sample_hb_body(self.options);
        let prefix = wrap_frame(Some(begin), None, &body, ChecksumSpec::Missing, true);
        let wrong_sum = fix_checksum(&prefix).wrapping_add(1);
        let wrong_str = format!("{wrong_sum:03}");

        self.push_raw(
            CaseMeta::new(
                true,
                "wf_cs_wrong",
                "Wrong CheckSum (10)",
                "CheckSum off by 1",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &body,
                ChecksumSpec::Custom(&wrong_str),
                true,
            )],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_cs_short",
                "Short CheckSum (10=5)",
                "CheckSum is 1 digit",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &body,
                ChecksumSpec::Custom("5"),
                true,
            )],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_cs_alpha",
                "Alphabetic CheckSum (10=XYZ)",
                "Non-numeric CheckSum",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &body,
                ChecksumSpec::Custom("XYZ"),
                true,
            )],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_cs_missing",
                "Missing CheckSum (10)",
                "Frame omits 10= trailer",
            ),
            vec![prefix],
        );
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_cs_no_soh",
                "Missing trailing SOH after CheckSum",
                "Valid 10=NNN without terminating 0x01 delimiter",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &body,
                ChecksumSpec::Valid,
                false,
            )],
        );
    }

    #[allow(clippy::too_many_lines)]
    fn add_wf_tag_syntax(&mut self) {
        let syntax_cases: &[(&str, &str, &str, &str, bool)] = &[
            (
                "wf_tag_no_eq",
                "Tag missing '=' separator",
                "Raw token without '=' in body",
                "BROKENTAG",
                false,
            ),
            (
                "wf_tag_empty_num",
                "Empty tag number (=AAPL)",
                "Leading '=' with missing tag number",
                "=AAPL",
                false,
            ),
            (
                "wf_tag_empty_val",
                "Empty tag value (55=)",
                "Tag 55= present with empty value",
                "55=",
                false,
            ),
            (
                "wf_tag_zero",
                "Tag number zero (0=foo)",
                "Illegal tag number 0=foo",
                "0=foo",
                false,
            ),
            (
                "wf_tag_neg",
                "Negative tag number (-5=foo)",
                "Negative tag identifier -5=foo",
                "-5=foo",
                true,
            ),
            (
                "wf_tag_alpha",
                "Non-numeric tag (SYM=AAPL)",
                "Alphabetic tag identifier SYM=AAPL",
                "SYM=AAPL",
                false,
            ),
            (
                "wf_tag_overflow",
                "Tag number overflow (99999999999=1)",
                "Tag number overflows u32",
                "99999999999=1",
                false,
            ),
        ];
        for &(id, title, detail, frag, quick) in syntax_cases {
            self.push(
                quick,
                TestCase {
                    id: id.to_owned(),
                    index: 0,
                    category: Category::WireFraming,
                    title: title.to_owned(),
                    detail: detail.to_owned(),
                    msg_type: "RAW".to_owned(),
                    disruptive: true,
                    flag_if_accepted: false,
                    random_case: None,
                    wire: WireMode::Framed {
                        msg_type: "0".to_owned(),
                        fields: Vec::new(),
                        header_overrides: Vec::new(),
                        raw_fragments: vec![frag.to_owned()],
                        advance_seq: true,
                    },
                },
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn add_wf_delimiters_and_stream(&mut self) {
        let begin = self.options.version.begin_string();
        let mut double_soh = sample_hb_body(self.options);
        double_soh.push(SOH);
        push_kv(&mut double_soh, "58", "AFTER_DOUBLE_SOH");
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_double_soh",
                "Double SOH delimiter (\\x01\\x01)",
                "Empty field from consecutive SOH bytes",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &double_soh,
                ChecksumSpec::Valid,
                true,
            )],
        );

        let mut nul_body = sample_hb_body(self.options);
        nul_body.extend_from_slice(b"58=HELLO\x00WORLD\x01");
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_embedded_nul",
                "Embedded NUL inside tag value",
                "Raw 0x00 byte inside tag 58",
            ),
            vec![wrap_frame(
                Some(begin),
                None,
                &nul_body,
                ChecksumSpec::Valid,
                true,
            )],
        );

        self.push(
            true,
            TestCase {
                id: "wf_oversized_16k".to_owned(),
                index: 0,
                category: Category::WireFraming,
                title: "Oversized 16 KiB Text(58) frame".to_owned(),
                detail: "Valid FIX Heartbeat carrying a 16384-byte Text(58) field".to_owned(),
                msg_type: "RAW".to_owned(),
                disruptive: true,
                flag_if_accepted: false,
                random_case: None,
                wire: WireMode::Framed {
                    msg_type: "0".to_owned(),
                    fields: vec![(58, long_string("OVERSIZED16K_", 16_384))],
                    header_overrides: Vec::new(),
                    raw_fragments: Vec::new(),
                    advance_seq: true,
                },
            },
        );

        let valid = wrap_frame(
            Some(begin),
            None,
            &sample_hb_body(self.options),
            ChecksumSpec::Valid,
            true,
        );
        let byte_chunks: Vec<Vec<u8>> = valid.iter().map(|&b| vec![b]).collect();
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_trickle_bytes",
                "Fragmented byte-by-byte trickle",
                "Valid FIX frame split into 1-byte TCP writes",
            ),
            byte_chunks,
        );

        let mut coalesced = valid;
        coalesced.extend_from_slice(b"GARBAGE\x00\xFF\xFE\x01NOT_A_FIX_FRAME");
        self.push_raw(
            CaseMeta::new(
                false,
                "wf_coalesced_garbage",
                "Coalesced valid frame + trailing garbage",
                "Valid Heartbeat immediately followed by binary garbage",
            ),
            vec![coalesced],
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Category::SessionHeader
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_session_header(&mut self) {
        self.add_sh_msgtype();
        self.add_sh_compids();
        self.add_sh_duplicates();
        self.add_sh_seqnum();
        self.add_sh_sending_time();
        self.add_sh_admin_hb_resend();
        self.add_sh_admin_reset_logon();
    }

    fn push_sh(
        &mut self,
        meta: CaseMeta,
        msg_type: &str,
        fields: Vec<(u32, String)>,
        header_overrides: Vec<(u32, Option<String>)>,
        advance_seq: bool,
    ) {
        self.push(
            meta.quick,
            TestCase {
                id: meta.id,
                index: 0,
                category: Category::SessionHeader,
                title: meta.title,
                detail: meta.detail,
                msg_type: msg_type.to_owned(),
                disruptive: true,
                flag_if_accepted: false,
                random_case: None,
                wire: WireMode::Framed {
                    msg_type: msg_type.to_owned(),
                    fields,
                    header_overrides,
                    raw_fragments: Vec::new(),
                    advance_seq,
                },
            },
        );
    }

    fn add_sh_msgtype(&mut self) {
        self.push_sh(
            CaseMeta::new(
                true,
                "sh_missing_35",
                "Missing MsgType (35)",
                "Standard header omits tag 35",
            ),
            "RAW",
            Vec::new(),
            vec![(35, None)],
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_empty_35",
                "Empty MsgType (35=)",
                "Header carries empty tag 35=",
            ),
            "RAW",
            Vec::new(),
            vec![(35, Some(String::new()))],
            true,
        );
        self.push_sh(
            CaseMeta::new(
                true,
                "sh_unknown_35",
                "Unknown MsgType (35=ZZZ)",
                "Unrecognized MsgType 35=ZZZ",
            ),
            "ZZZ",
            vec![(58, "UNKNOWN_MSGTYPE".into())],
            Vec::new(),
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_oversized_35",
                "Oversized MsgType (35)",
                "64-byte string in tag 35",
            ),
            "RAW",
            Vec::new(),
            vec![(35, Some(long_string("MSG", 64)))],
            true,
        );
        let order = self.base_new_order();
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_lowercase_35",
                "Lowercase MsgType (35=d)",
                "Lowercase 35=d instead of 35=D",
            ),
            "d",
            order,
            Vec::new(),
            true,
        );
    }

    fn add_sh_compids(&mut self) {
        self.push_sh(
            CaseMeta::new(
                true,
                "sh_wrong_49",
                "Wrong SenderCompID (49)",
                "SenderCompID mismatches session",
            ),
            "0",
            Vec::new(),
            vec![(49, Some("ROGUE_SENDER".into()))],
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_wrong_56",
                "Wrong TargetCompID (56)",
                "TargetCompID mismatches peer",
            ),
            "0",
            Vec::new(),
            vec![(56, Some("WRONG_TARGET".into()))],
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_empty_49",
                "Empty SenderCompID (49=)",
                "Blank SenderCompID 49=",
            ),
            "0",
            Vec::new(),
            vec![(49, Some(String::new()))],
            true,
        );
    }

    fn add_sh_duplicates(&mut self) {
        let cases: &[(&str, &str, &str, u32, &str)] = &[
            (
                "sh_dup_35",
                "Duplicate header tag 35 (MsgType)",
                "Second 35=0 tag in body",
                35,
                "0",
            ),
            (
                "sh_dup_34",
                "Duplicate header tag 34 (MsgSeqNum)",
                "Second 34=99999 tag in body",
                34,
                "99999",
            ),
            (
                "sh_dup_49",
                "Duplicate header tag 49 (SenderCompID)",
                "Second 49=DUP_SENDER tag",
                49,
                "DUP_SENDER",
            ),
            (
                "sh_dup_52",
                "Duplicate header tag 52 (SendingTime)",
                "Second 52= timestamp tag",
                52,
                SAMPLE_TS,
            ),
        ];
        for &(id, title, detail, tag, val) in cases {
            self.push_sh(
                CaseMeta::new(false, id, title, detail),
                "0",
                vec![(tag, val.to_owned())],
                Vec::new(),
                true,
            );
        }
    }

    fn add_sh_seqnum(&mut self) {
        let cases: &[(&str, &str, &str, &str, bool)] = &[
            (
                "sh_seq_zero",
                "Invalid MsgSeqNum (34=0)",
                "Zero sequence number",
                "0",
                false,
            ),
            (
                "sh_seq_neg",
                "Invalid MsgSeqNum (34=-1)",
                "Negative sequence number",
                "-1",
                true,
            ),
            (
                "sh_seq_alpha",
                "Invalid MsgSeqNum (34=ABC)",
                "Non-numeric sequence number",
                "ABC",
                false,
            ),
            (
                "sh_seq_overflow",
                "Invalid MsgSeqNum (34 overflow)",
                "Sequence number overflows u64",
                "99999999999999999999999",
                false,
            ),
        ];
        for &(id, title, detail, val, quick) in cases {
            self.push_sh(
                CaseMeta::new(quick, id, title, detail),
                "0",
                Vec::new(),
                vec![(34, Some(val.to_owned()))],
                false,
            );
        }
    }

    fn add_sh_sending_time(&mut self) {
        let cases: &[(&str, &str, &str, &str, bool)] = &[
            (
                "sh_time_stale",
                "Stale SendingTime (52)",
                "SendingTime 26 years in the past",
                "20000101-00:00:00.000",
                false,
            ),
            (
                "sh_time_future",
                "Far-future SendingTime (52)",
                "SendingTime in year 2099",
                "20991231-23:59:59.999",
                false,
            ),
            (
                "sh_time_impossible",
                "Impossible calendar SendingTime (52)",
                "Feb 30 at 25:61:99.999",
                "20260230-25:61:99.999",
                true,
            ),
            (
                "sh_time_alpha",
                "Non-timestamp SendingTime (52=NOTATIME)",
                "Alphabetic SendingTime",
                "NOTATIME",
                false,
            ),
        ];
        for &(id, title, detail, ts, quick) in cases {
            self.push_sh(
                CaseMeta::new(quick, id, title, detail),
                "0",
                Vec::new(),
                vec![(52, Some(ts.to_owned()))],
                true,
            );
        }
    }

    fn add_sh_admin_hb_resend(&mut self) {
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_testreq_no_112",
                "TestRequest (35=1) without TestReqID (112)",
                "TestRequest omits tag 112",
            ),
            "1",
            Vec::new(),
            Vec::new(),
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_hb_order_fields",
                "Heartbeat (35=0) stuffed with order fields",
                "Heartbeat carries 55/54/38",
            ),
            "0",
            vec![
                (55, self.options.symbol.clone()),
                (54, "1".into()),
                (38, "100".into()),
            ],
            Vec::new(),
            true,
        );
        self.push_sh(
            CaseMeta::new(
                true,
                "sh_resend_inverted",
                "ResendRequest (35=2) inverted range (7=100|16=50)",
                "BeginSeqNo > EndSeqNo",
            ),
            "2",
            vec![(7, "100".into()), (16, "50".into())],
            Vec::new(),
            true,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_resend_zero",
                "ResendRequest (35=2) with BeginSeqNo 7=0",
                "Illegal 7=0 in ResendRequest",
            ),
            "2",
            vec![(7, "0".into()), (16, "0".into())],
            Vec::new(),
            true,
        );
    }

    fn add_sh_admin_reset_logon(&mut self) {
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_seqreset_backwards",
                "SequenceReset (35=4) backwards NewSeqNo (36=1)",
                "GapFill moves seq backwards",
            ),
            "4",
            vec![(123, "Y".into()), (36, "1".into())],
            Vec::new(),
            false,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_seqreset_no_36",
                "SequenceReset (35=4) missing NewSeqNo (36)",
                "SequenceReset omits tag 36",
            ),
            "4",
            vec![(123, "Y".into())],
            Vec::new(),
            false,
        );
        self.push_sh(
            CaseMeta::new(
                false,
                "sh_dup_logon_neg_hb",
                "Duplicate live Logon (35=A) with 108=-5",
                "Live Logon with negative HeartBtInt",
            ),
            "A",
            vec![(98, "0".into()), (108, "-5".into())],
            Vec::new(),
            true,
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Category::FieldTypes
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_field_types(&mut self) {
        match self.options.side {
            Side::Client => {
                self.add_ft_client_d_qty();
                self.add_ft_client_d_price();
                self.add_ft_client_d_enums();
                self.add_ft_client_d_dates();
                self.add_ft_client_d_ids();
                self.add_ft_client_d_acct_text();
                self.add_ft_client_g_f();
                self.add_ft_client_h_ab();
                self.add_ft_client_e_q();
            }
            Side::Venue => {
                self.add_ft_venue_exec_numeric();
                self.add_ft_venue_exec_enums();
                self.add_ft_venue_exec_strings();
                self.add_ft_venue_cancel_reject();
            }
        }
        self.add_ft_custom_tags();
        self.add_ft_custom_values();
    }

    fn push_ft_mut(
        &mut self,
        meta: CaseMeta,
        msg_type: &str,
        mut base: Vec<(u32, String)>,
        tag: u32,
        val: impl Into<String>,
    ) {
        set_tag(&mut base, tag, val);
        self.push_framed(Category::FieldTypes, msg_type, meta, base, true);
    }

    fn add_ft_client_d_qty(&mut self) {
        let qty_vals: &[(&str, &str, bool)] = &[
            ("neg", "-100", true),
            ("zero", "0", false),
            ("nan", "NaN", true),
            ("inf", "Infinity", false),
            ("overflow", "9223372036854775808", false),
            ("fractional", "100.5", false),
            ("alpha", "ABC", false),
        ];
        for &(slug, val, quick) in qty_vals {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                quick,
                format!("ft_d_38_{slug}"),
                format!("NewOrderSingle(D) invalid OrderQty(38)={val}"),
                format!("Tag 38 set to hostile quantity ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 38, val);
        }
    }

    fn add_ft_client_d_price(&mut self) {
        let px_vals: &[(&str, &str, bool)] = &[
            ("neg", "-0.01", true),
            ("zero", "0", false),
            ("nan", "NaN", false),
            ("inf", "Inf", false),
            ("overflow", "1e308", false),
            ("currency", "$100.00", false),
            ("comma", "100,50", false),
        ];
        for &(slug, val, quick) in px_vals {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                quick,
                format!("ft_d_44_{slug}"),
                format!("NewOrderSingle(D) invalid Price(44)={val}"),
                format!("Tag 44 set to hostile price ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 44, val);
        }
        for &(slug, val) in &[("neg", "-5.00"), ("nan", "NaN"), ("overflow", "1e308")] {
            let mut base = self.base_new_order();
            set_tag(&mut base, 40, "4");
            let meta = CaseMeta::new(
                false,
                format!("ft_d_99_{slug}"),
                format!("NewOrderSingle(D) invalid StopPx(99)={val}"),
                format!("StopLimit order with hostile StopPx(99) ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 99, val);
        }
    }

    fn add_ft_client_d_enums(&mut self) {
        let enum_specs: &[TagValSpec<'_>] = &[
            (
                54,
                "Side",
                &[
                    ("9", "9", true),
                    ("z", "Z", false),
                    ("neg", "-1", false),
                    ("word", "INVALID", false),
                ],
            ),
            (
                40,
                "OrdType",
                &[
                    ("z", "Z", false),
                    ("9", "9", false),
                    ("word", "INVALID", false),
                ],
            ),
            (
                59,
                "TimeInForce",
                &[
                    ("9", "9", false),
                    ("z", "Z", false),
                    ("word", "INVALID", false),
                ],
            ),
            (
                21,
                "HandlInst",
                &[("9", "9", false), ("z", "Z", false), ("0", "0", false)],
            ),
        ];
        for &(tag, name, vals) in enum_specs {
            for &(slug, val, quick) in vals {
                let base = self.base_new_order();
                let meta = CaseMeta::new(
                    quick,
                    format!("ft_d_{tag}_{slug}"),
                    format!("NewOrderSingle(D) invalid {name}({tag})={val}"),
                    format!("Out-of-range enum value for tag {tag}"),
                );
                self.push_ft_mut(meta, "D", base, tag, val);
            }
        }
        if self.options.version == Version::Fix42 {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                false,
                "ft_d_40_fix42_pegged",
                "NewOrderSingle(D) FIX.4.4 OrdType(40=P) on FIX.4.2",
                "Version-mismatched Pegged enum 40=P on FIX.4.2 session",
            );
            self.push_ft_mut(meta, "D", base, 40, "P");
        }
    }

    fn add_ft_client_d_dates(&mut self) {
        for &(slug, val) in &[
            ("leap", "20260229-12:00:00.000"),
            ("time", "20260115-25:61:61.999"),
            ("alpha", "NOTATIME"),
            ("iso", "2026-01-01T00:00:00Z"),
        ] {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                false,
                format!("ft_d_60_{slug}"),
                format!("NewOrderSingle(D) invalid TransactTime(60)={val}"),
                format!("Malformed UTCTimestamp in tag 60 ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 60, val);
        }
        for &(slug, val) in &[
            ("leap", "20260229"),
            ("m13", "20261301"),
            ("d00", "20260100"),
            ("alpha", "TODAY"),
        ] {
            let mut base = self.base_new_order();
            set_tag(&mut base, 59, "6");
            let meta = CaseMeta::new(
                false,
                format!("ft_d_432_{slug}"),
                format!("NewOrderSingle(D) invalid ExpireDate(432)={val}"),
                format!("Impossible LocalMktDate on GTD order ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 432, val);
        }
    }

    fn add_ft_client_d_ids(&mut self) {
        let s512 = long_string("LONG512_", 512);
        let s4096 = long_string("LONG4096_", 4096);
        let clord_cases: Vec<(&str, String, bool)> = vec![
            ("empty", String::new(), false),
            ("len512", s512.clone(), false),
            ("len4096", s4096, false),
            ("sqli", "' OR 1=1;--".into(), true),
            ("fmt", "%s%s%n%x".into(), false),
            ("crlf", "CL\r\n8=FIX.4.4".into(), false),
            ("emoji", "CL\u{1F680}".into(), false),
        ];
        for (slug, val, quick) in clord_cases {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                quick,
                format!("ft_d_11_{slug}"),
                format!("NewOrderSingle(D) hostile ClOrdID(11) [{slug}]"),
                format!("Hostile string payload in tag 11 ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 11, val);
        }
        let sym_cases: Vec<(&str, String)> = vec![
            ("empty", String::new()),
            ("len512", s512),
            ("sqli", "' OR 1=1;--".into()),
            ("xss", "<script>alert(1)</script>".into()),
            ("json", "{\"symbol\":\"AAPL\"}".into()),
            ("emoji", "AAPL\u{1F680}".into()),
        ];
        for (slug, val) in sym_cases {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                false,
                format!("ft_d_55_{slug}"),
                format!("NewOrderSingle(D) hostile Symbol(55) [{slug}]"),
                format!("Hostile string payload in tag 55 ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 55, val);
        }
    }

    fn add_ft_client_d_acct_text(&mut self) {
        let s512 = long_string("LONG512_", 512);
        let s4096 = long_string("LONG4096_", 4096);
        let acct_cases: Vec<(&str, String)> = vec![
            ("len512", s512),
            ("sqli", "' OR 1=1;--".into()),
            ("fmt", "%s%s%n%x".into()),
            ("traversal", "../../etc/passwd".into()),
        ];
        for (slug, val) in acct_cases {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                false,
                format!("ft_d_1_{slug}"),
                format!("NewOrderSingle(D) hostile Account(1) [{slug}]"),
                format!("Hostile string payload in tag 1 ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 1, val);
        }
        let text_cases: Vec<(&str, String, bool)> = vec![
            ("len4096", s4096, true),
            ("sqli", "' OR 1=1;--".into(), false),
            ("fmt", "%s%s%n%x".into(), false),
            ("xss", "<script>alert(1)</script>".into(), false),
            ("json", "{\"order\":1}".into(), false),
            ("crlf", "TXT\r\n8=FIX.4.4".into(), false),
            ("emoji", "NOTE\u{1F680}".into(), false),
        ];
        for (slug, val, quick) in text_cases {
            let base = self.base_new_order();
            let meta = CaseMeta::new(
                quick,
                format!("ft_d_58_{slug}"),
                format!("NewOrderSingle(D) hostile Text(58) [{slug}]"),
                format!("Hostile string payload in tag 58 ({slug})"),
            );
            self.push_ft_mut(meta, "D", base, 58, val);
        }
    }

    fn add_ft_client_g_f(&mut self) {
        let s512 = long_string("LONG512_", 512);
        let g_cases: Vec<(&str, u32, String)> = vec![
            ("38_neg", 38, "-100".into()),
            ("38_nan", 38, "NaN".into()),
            ("44_neg", 44, "-0.01".into()),
            ("44_inf", 44, "Inf".into()),
            ("54_bad", 54, "9".into()),
            ("40_bad", 40, "Z".into()),
            ("11_512", 11, s512),
            ("41_sqli", 41, "' OR 1=1;--".into()),
        ];
        for (slug, tag, val) in g_cases {
            let base = self.base_replace();
            let meta = CaseMeta::new(
                false,
                format!("ft_g_{slug}"),
                format!("Replace(G) hostile tag {tag} [{slug}]"),
                format!("OrderCancelReplaceRequest with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "G", base, tag, val);
        }
        for &(slug, tag, val) in &[
            ("38_neg", 38u32, "-1"),
            ("38_alpha", 38, "ABC"),
            ("54_bad", 54, "Z"),
            ("60_bad", 60, "NOTATIME"),
            ("41_xss", 41, "<script>alert(1)</script>"),
        ] {
            let base = self.base_cancel();
            let meta = CaseMeta::new(
                false,
                format!("ft_f_{slug}"),
                format!("Cancel(F) hostile tag {tag} [{slug}]"),
                format!("OrderCancelRequest with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "F", base, tag, val);
        }
    }

    fn add_ft_client_h_ab(&mut self) {
        let s512 = long_string("LONG512_", 512);
        for (slug, tag, val) in [
            ("54_bad", 54u32, "9".to_owned()),
            ("55_empty", 55, String::new()),
            ("11_sqli", 11, "' OR 1=1;--".to_owned()),
            ("55_512", 55, s512),
        ] {
            let base = self.base_status();
            let meta = CaseMeta::new(
                false,
                format!("ft_h_{slug}"),
                format!("Status(H) hostile tag {tag} [{slug}]"),
                format!("OrderStatusRequest with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "H", base, tag, val);
        }
        for &(slug, tag, val) in &[
            ("38_neg", 38u32, "-50"),
            ("44_nan", 44, "NaN"),
            ("54_bad", 54, "Z"),
            ("623_neg", 623, "-1"),
            ("624_bad", 624, "9"),
        ] {
            let base = self.base_multileg();
            let meta = CaseMeta::new(
                false,
                format!("ft_ab_{slug}"),
                format!("Multileg(AB) hostile tag {tag} [{slug}]"),
                format!("NewOrderMultileg with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "AB", base, tag, val);
        }
    }

    fn add_ft_client_e_q(&mut self) {
        let s512 = long_string("LONG512_", 512);
        for (slug, tag, val) in [
            ("38_zero", 38u32, "0".to_owned()),
            ("54_bad", 54, "Z".to_owned()),
            ("68_neg", 68, "-1".to_owned()),
            ("66_512", 66, s512),
        ] {
            let base = self.base_list();
            let meta = CaseMeta::new(
                false,
                format!("ft_e_{slug}"),
                format!("NewOrderList(E) hostile tag {tag} [{slug}]"),
                format!("NewOrderList with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "E", base, tag, val);
        }
        for &(slug, tag, val) in &[
            ("530_9", 530u32, "9"),
            ("530_z", 530, "Z"),
            ("54_bad", 54, "Z"),
            ("60_bad", 60, "NOTATIME"),
        ] {
            let base = self.base_mass_cancel();
            let meta = CaseMeta::new(
                false,
                format!("ft_q_{slug}"),
                format!("MassCancel(q) hostile tag {tag} [{slug}]"),
                format!("OrderMassCancelRequest with invalid tag {tag}"),
            );
            self.push_ft_mut(meta, "q", base, tag, val);
        }
    }

    fn add_ft_venue_exec_numeric(&mut self) {
        let specs: &[TagValSpec<'_>] = &[
            (
                32,
                "LastQty",
                &[
                    ("neg", "-10", true),
                    ("nan", "NaN", false),
                    ("overflow", "9223372036854775808", false),
                    ("frac", "10.5", false),
                ],
            ),
            (
                14,
                "CumQty",
                &[
                    ("neg", "-5", false),
                    ("nan", "NaN", false),
                    ("overflow", "9223372036854775808", false),
                ],
            ),
            (
                151,
                "LeavesQty",
                &[
                    ("neg", "-100", true),
                    ("inf", "Infinity", false),
                    ("alpha", "ABC", false),
                ],
            ),
            (
                31,
                "LastPx",
                &[
                    ("neg", "-0.01", true),
                    ("nan", "NaN", false),
                    ("inf", "Inf", false),
                    ("currency", "$100.00", false),
                ],
            ),
            (
                6,
                "AvgPx",
                &[
                    ("neg", "-50.00", false),
                    ("nan", "NaN", false),
                    ("overflow", "1e308", false),
                    ("alpha", "FREE", false),
                ],
            ),
        ];
        for &(tag, name, vals) in specs {
            for &(slug, val, quick) in vals {
                let base = self.base_exec_report();
                let meta = CaseMeta::new(
                    quick,
                    format!("ft_8_{tag}_{slug}"),
                    format!("ExecReport(8) invalid {name}({tag})={val}"),
                    format!("Hostile numeric value in ExecutionReport tag {tag}"),
                );
                self.push_ft_mut(meta, "8", base, tag, val);
            }
        }
    }

    fn add_ft_venue_exec_enums(&mut self) {
        let enum_specs: &[TagValSpec<'_>] = &[
            (
                150,
                "ExecType",
                &[
                    ("z", "Z", true),
                    ("9", "9", false),
                    ("word", "INVALID", false),
                ],
            ),
            (
                39,
                "OrdStatus",
                &[
                    ("z", "Z", false),
                    ("9", "9", false),
                    ("word", "INVALID", false),
                ],
            ),
            (
                54,
                "Side",
                &[("z", "Z", false), ("9", "9", false), ("neg", "-1", false)],
            ),
        ];
        for &(tag, name, vals) in enum_specs {
            for &(slug, val, quick) in vals {
                let base = self.base_exec_report();
                let meta = CaseMeta::new(
                    quick,
                    format!("ft_8_{tag}_{slug}"),
                    format!("ExecReport(8) invalid {name}({tag})={val}"),
                    format!("Out-of-range enum in ExecutionReport tag {tag}"),
                );
                self.push_ft_mut(meta, "8", base, tag, val);
            }
        }
        if self.options.version == Version::Fix42 {
            let base = self.base_exec_report();
            let meta = CaseMeta::new(
                false,
                "ft_8_150_fix42_trade",
                "ExecReport(8) FIX.4.4 ExecType(150=F) on FIX.4.2",
                "Version-mismatched ExecType 150=F on FIX.4.2 session",
            );
            self.push_ft_mut(meta, "8", base, 150, "F");
        }
    }

    fn add_ft_venue_exec_strings(&mut self) {
        let s512 = long_string("LONG512_", 512);
        let s4096 = long_string("LONG4096_", 4096);
        let str_cases: Vec<(u32, &str, String, bool)> = vec![
            (17, "empty", String::new(), false),
            (17, "len512", s512.clone(), false),
            (17, "sqli", "' OR 1=1;--".into(), true),
            (17, "fmt", "%s%s%n%x".into(), false),
            (17, "crlf", "E1\r\n8=FIX.4.4".into(), false),
            (37, "empty", String::new(), false),
            (37, "len512", s512, false),
            (37, "xss", "<script>alert(1)</script>".into(), false),
            (37, "json", "{\"oid\":1}".into(), false),
            (60, "leap", "20260229-12:00:00.000".into(), false),
            (60, "time", "20260115-25:61:61.999".into(), false),
            (60, "alpha", "NOTATIME".into(), false),
            (58, "len4096", s4096, true),
            (58, "sqli", "' OR 1=1;--".into(), false),
            (58, "xss", "<script>alert(1)</script>".into(), false),
            (58, "fmt", "%s%s%n%x".into(), false),
            (58, "crlf", "TXT\r\n8=FIX.4.4".into(), false),
            (58, "emoji", "FILL\u{1F680}".into(), false),
        ];
        for (tag, slug, val, quick) in str_cases {
            let base = self.base_exec_report();
            let meta = CaseMeta::new(
                quick,
                format!("ft_8_{tag}_{slug}"),
                format!("ExecReport(8) hostile tag {tag} [{slug}]"),
                format!("Hostile payload in ExecutionReport tag {tag} ({slug})"),
            );
            self.push_ft_mut(meta, "8", base, tag, val);
        }
    }

    fn add_ft_venue_cancel_reject(&mut self) {
        let s512 = long_string("LONG512_", 512);
        let s4096 = long_string("LONG4096_", 4096);
        let cases: Vec<(u32, &str, String)> = vec![
            (434, "9", "9".into()),
            (434, "z", "Z".into()),
            (434, "0", "0".into()),
            (102, "99", "99".into()),
            (102, "neg", "-1".into()),
            (102, "alpha", "ABC".into()),
            (39, "z", "Z".into()),
            (39, "9", "9".into()),
            (37, "len512", s512),
            (37, "sqli", "' OR 1=1;--".into()),
            (60, "time", "20260115-25:61:61.999".into()),
            (60, "alpha", "NOTATIME".into()),
            (58, "len4096", s4096),
            (58, "xss", "<script>alert(1)</script>".into()),
            (58, "crlf", "REJ\r\n8=FIX.4.4".into()),
        ];
        for (tag, slug, val) in cases {
            let base = self.base_cancel_reject();
            let meta = CaseMeta::new(
                false,
                format!("ft_9_{tag}_{slug}"),
                format!("CancelReject(9) hostile tag {tag} [{slug}]"),
                format!("Hostile value in OrderCancelReject tag {tag} ({slug})"),
            );
            self.push_ft_mut(meta, "9", base, tag, val);
        }
    }

    fn add_ft_custom_tags(&mut self) {
        let msg_type = match self.options.side {
            Side::Client => "D",
            Side::Venue => "8",
        };
        let custom_tags = self.options.custom_tags.clone();
        let custom_values = self.options.custom_values.clone();

        for tag in custom_tags {
            let bank = corpus::bank_for(corpus::kind_for_tag(tag));
            let limit = if self.options.quick_subset {
                2
            } else {
                bank.len()
            };
            for (idx, &(slug, val)) in bank.iter().take(limit).enumerate() {
                let base = self.base_app_msg();
                let meta = CaseMeta::new(
                    idx == 0,
                    format!("ft_custom_tag_{tag}_{slug}"),
                    format!("Custom tag {tag} hostile value [{slug}]"),
                    format!("Operator-configured custom tag {tag}={val}"),
                );
                self.push_ft_mut(meta, msg_type, base, tag, val);
            }
            for (idx, val) in custom_values.iter().enumerate() {
                let base = self.base_app_msg();
                let meta = CaseMeta::new(
                    idx == 0,
                    format!("ft_custom_tag_{tag}_val_{idx}"),
                    format!("Custom tag {tag} with custom value #{idx}"),
                    format!("Operator custom tag {tag} set to '{val}'"),
                );
                self.push_ft_mut(meta, msg_type, base, tag, val.clone());
            }
        }
    }

    fn add_ft_custom_values(&mut self) {
        let msg_type = match self.options.side {
            Side::Client => "D",
            Side::Venue => "8",
        };
        let custom_values = self.options.custom_values.clone();
        for (idx, val) in custom_values.iter().enumerate() {
            for &tag in &[55u32, 11, 38, 44, 58] {
                let base = self.base_app_msg();
                let meta = CaseMeta::new(
                    idx == 0 && tag == 55,
                    format!("ft_custom_val_{idx}_tag_{tag}"),
                    format!("Custom value #{idx} injected into tag {tag}"),
                    format!("Operator custom value '{val}' placed in tag {tag}"),
                );
                self.push_ft_mut(meta, msg_type, base, tag, val.clone());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Category::RequiredDuplicate
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_required_duplicate(&mut self) {
        match self.options.side {
            Side::Client => {
                self.add_rd_client_omit_d_g();
                self.add_rd_client_omit_f();
                self.add_rd_client_duplicates();
            }
            Side::Venue => {
                self.add_rd_venue_omit();
                self.add_rd_venue_duplicates();
            }
        }
        self.add_rd_unknown();
        self.add_rd_leakage();
    }

    fn add_rd_client_omit_d_g(&mut self) {
        let mut d_req: Vec<(u32, &str, bool)> = vec![
            (11, "ClOrdID", true),
            (55, "Symbol", true),
            (54, "Side", false),
            (38, "OrderQty", false),
            (40, "OrdType", false),
            (60, "TransactTime", false),
        ];
        if self.options.version == Version::Fix42 {
            d_req.push((21, "HandlInst", false));
        }
        for (tag, name, quick) in d_req {
            let mut fields = self.base_new_order();
            remove_tag(&mut fields, tag);
            let meta = CaseMeta::new(
                quick,
                format!("rd_d_omit_{tag}"),
                format!("NewOrderSingle(D) missing required {name}({tag})"),
                format!("Omitted required tag {tag} from 35=D"),
            );
            self.push_framed(Category::RequiredDuplicate, "D", meta, fields, true);
        }
        for &(tag, name, quick) in &[
            (11u32, "ClOrdID", false),
            (41, "OrigClOrdID", true),
            (55, "Symbol", false),
            (54, "Side", false),
            (38, "OrderQty", false),
            (40, "OrdType", false),
        ] {
            let mut fields = self.base_replace();
            remove_tag(&mut fields, tag);
            let meta = CaseMeta::new(
                quick,
                format!("rd_g_omit_{tag}"),
                format!("Replace(G) missing required {name}({tag})"),
                format!("Omitted required tag {tag} from 35=G"),
            );
            self.push_framed(Category::RequiredDuplicate, "G", meta, fields, true);
        }
    }

    fn add_rd_client_omit_f(&mut self) {
        for &(tag, name) in &[
            (11u32, "ClOrdID"),
            (41, "OrigClOrdID"),
            (55, "Symbol"),
            (54, "Side"),
            (38, "OrderQty"),
        ] {
            let mut fields = self.base_cancel();
            remove_tag(&mut fields, tag);
            let meta = CaseMeta::new(
                false,
                format!("rd_f_omit_{tag}"),
                format!("Cancel(F) missing required {name}({tag})"),
                format!("Omitted required tag {tag} from 35=F"),
            );
            self.push_framed(Category::RequiredDuplicate, "F", meta, fields, true);
        }
    }

    fn add_rd_client_duplicates(&mut self) {
        let alt = self.alt_symbol();
        let sym = self.options.symbol.clone();
        let dups: Vec<(&str, u32, &str, String, String, bool)> = vec![
            ("55", 55, "Symbol", sym, alt.into(), true),
            ("54", 54, "Side", "1".into(), "2".into(), false),
            ("38", 38, "OrderQty", "100".into(), "999999".into(), false),
            ("44", 44, "Price", "100.00".into(), "0.01".into(), false),
            (
                "11",
                11,
                "ClOrdID",
                "DUP-CL-A".into(),
                "DUP-CL-B".into(),
                false,
            ),
        ];
        for (slug, tag, name, first, second, quick) in dups {
            let mut fields = self.base_new_order();
            set_tag(&mut fields, tag, first.clone());
            fields.push((tag, second.clone()));
            let meta = CaseMeta::new(
                quick,
                format!("rd_d_dup_{slug}"),
                format!("Duplicate conflicting {name}({tag}={first}|{tag}={second})"),
                format!("Top-level tag {tag} appears twice with conflicting values"),
            );
            self.push_framed(Category::RequiredDuplicate, "D", meta, fields, true);
        }
    }

    fn add_rd_venue_omit(&mut self) {
        for &(tag, name, quick) in &[
            (37u32, "OrderID", true),
            (17, "ExecID", true),
            (150, "ExecType", false),
            (39, "OrdStatus", false),
            (55, "Symbol", false),
            (54, "Side", false),
            (151, "LeavesQty", false),
            (14, "CumQty", false),
            (6, "AvgPx", false),
        ] {
            let mut fields = self.base_exec_report();
            remove_tag(&mut fields, tag);
            let meta = CaseMeta::new(
                quick,
                format!("rd_8_omit_{tag}"),
                format!("ExecReport(8) missing required {name}({tag})"),
                format!("Omitted required tag {tag} from 35=8"),
            );
            self.push_framed(Category::RequiredDuplicate, "8", meta, fields, true);
        }
        for &(tag, name, quick) in &[
            (37u32, "OrderID", false),
            (11, "ClOrdID", false),
            (41, "OrigClOrdID", true),
            (39, "OrdStatus", false),
            (434, "CxlRejResponseTo", false),
        ] {
            let mut fields = self.base_cancel_reject();
            remove_tag(&mut fields, tag);
            let meta = CaseMeta::new(
                quick,
                format!("rd_9_omit_{tag}"),
                format!("CancelReject(9) missing required {name}({tag})"),
                format!("Omitted required tag {tag} from 35=9"),
            );
            self.push_framed(Category::RequiredDuplicate, "9", meta, fields, true);
        }
    }

    fn add_rd_venue_duplicates(&mut self) {
        for &(slug, tag, name, first, second, quick) in &[
            ("39", 39u32, "OrdStatus", "0", "2", true),
            ("150", 150, "ExecType", "0", "F", false),
            ("17", 17, "ExecID", "E1", "E2", false),
            ("14", 14, "CumQty", "0", "100", false),
        ] {
            let mut fields = self.base_exec_report();
            set_tag(&mut fields, tag, first);
            fields.push((tag, second.into()));
            let meta = CaseMeta::new(
                quick,
                format!("rd_8_dup_{slug}"),
                format!("Duplicate conflicting {name}({tag}={first}|{tag}={second})"),
                format!("Top-level tag {tag} appears twice on 35=8"),
            );
            self.push_framed(Category::RequiredDuplicate, "8", meta, fields, true);
        }
    }

    fn add_rd_unknown(&mut self) {
        let msg_type = match self.options.side {
            Side::Client => "D",
            Side::Venue => "8",
        };
        for &(slug, tag, val) in &[
            ("9999", 9999u32, "1"),
            ("50000", 50_000, "GARBAGE"),
            ("65535", 65_535, "X"),
        ] {
            let mut fields = self.base_app_msg();
            fields.push((tag, val.into()));
            let meta = CaseMeta::new(
                false,
                format!("rd_unk_{slug}"),
                format!("Unknown custom tag ({tag}={val})"),
                format!("Undefined custom tag {tag} appended to 35={msg_type}"),
            );
            self.push_framed(Category::RequiredDuplicate, msg_type, meta, fields, false);
        }
        let mut burst = self.base_app_msg();
        for n in 0..40u32 {
            burst.push((50_001 + n, format!("UNK{n}")));
        }
        let meta = CaseMeta::new(
            true,
            "rd_unk_burst40",
            "Burst of 40 undefined tags (50001..50040)",
            "Message bloated with 40 undefined custom tags",
        );
        self.push_framed(Category::RequiredDuplicate, msg_type, meta, burst, false);
    }

    fn add_rd_leakage(&mut self) {
        let mut leak = self.base_app_msg();
        match self.options.side {
            Side::Client => {
                leak.extend([
                    (17, "LEAK-EXEC-1".into()),
                    (151, "50".into()),
                    (39, "1".into()),
                ]);
                let meta = CaseMeta::new(
                    true,
                    "rd_leak_er_in_d",
                    "Cross-message leakage: ExecReport tags (17/151/39) inside 35=D",
                    "ExecutionReport-only tags injected into NewOrderSingle",
                );
                self.push_framed(Category::RequiredDuplicate, "D", meta, leak, true);
            }
            Side::Venue => {
                leak.extend([(40, "2".into()), (59, "0".into()), (41, "LEAK-ORIG".into())]);
                let meta = CaseMeta::new(
                    true,
                    "rd_leak_ord_in_8",
                    "Cross-message leakage: order tags (40/59/41) inside 35=8",
                    "Order-only tags injected into ExecutionReport",
                );
                self.push_framed(Category::RequiredDuplicate, "8", meta, leak, true);
            }
        }
        let hb_meta = CaseMeta::new(
            false,
            "rd_leak_ord_in_0",
            "Cross-message leakage: order tags (38/44) inside Heartbeat(35=0)",
            "Application order tags 38 and 44 leaked into admin Heartbeat",
        );
        self.push_framed(
            Category::RequiredDuplicate,
            "0",
            hb_meta,
            vec![(38, "100".into()), (44, "150.00".into())],
            false,
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Category::RepeatingGroups
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_repeating_groups(&mut self) {
        self.add_rg_parties_counts();
        self.add_rg_parties_structure();
        match self.options.side {
            Side::Client => {
                self.add_rg_client_legs();
                self.add_rg_client_orders();
                self.add_rg_client_sec_alt();
            }
            Side::Venue => self.add_rg_venue_contra(),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn add_rg_parties_counts(&mut self) {
        let msg_type = match self.options.side {
            Side::Client => "D",
            Side::Venue => "8",
        };
        let specs: Vec<GroupCase<'_>> = vec![
            (
                "rg_453_high",
                "NoPartyIDs(453=5) with only 1 entry",
                "Declared count exceeds actual Party entries",
                vec![
                    (453, "5".into()),
                    (448, "P1".into()),
                    (447, "D".into()),
                    (452, "1".into()),
                ],
                true,
            ),
            (
                "rg_453_low",
                "NoPartyIDs(453=1) with 3 entries",
                "Declared count smaller than actual Party entries",
                vec![
                    (453, "1".into()),
                    (448, "P1".into()),
                    (447, "D".into()),
                    (452, "1".into()),
                    (448, "P2".into()),
                    (447, "D".into()),
                    (452, "3".into()),
                    (448, "P3".into()),
                    (447, "D".into()),
                    (452, "12".into()),
                ],
                false,
            ),
            (
                "rg_453_zero",
                "NoPartyIDs(453=0)",
                "Zero repeating-group count",
                vec![(453, "0".into())],
                false,
            ),
            (
                "rg_453_neg",
                "NoPartyIDs(453=-2)",
                "Negative repeating-group count",
                vec![(453, "-2".into())],
                false,
            ),
            (
                "rg_453_alpha",
                "NoPartyIDs(453=TWO)",
                "Non-numeric repeating-group count",
                vec![(453, "TWO".into())],
                false,
            ),
            (
                "rg_453_oom",
                "NoPartyIDs(453=999999) OOM-bait",
                "Huge repeating-group count with 1 entry",
                vec![
                    (453, "999999".into()),
                    (448, "P1".into()),
                    (447, "D".into()),
                    (452, "1".into()),
                ],
                true,
            ),
        ];
        for (id, title, detail, extra, quick) in specs {
            let mut fields = self.base_app_msg();
            fields.extend(extra);
            let meta = CaseMeta::new(quick, id, title, detail);
            self.push_framed(Category::RepeatingGroups, msg_type, meta, fields, true);
        }
    }

    fn add_rg_parties_structure(&mut self) {
        let msg_type = match self.options.side {
            Side::Client => "D",
            Side::Venue => "8",
        };
        let specs: Vec<GroupCase<'_>> = vec![
            (
                "rg_453_no_delim",
                "NoPartyIDs(453=1) missing delimiter PartyID(448)",
                "First entry omits required delimiter tag 448",
                vec![(453, "1".into()), (447, "D".into()), (452, "1".into())],
                true,
            ),
            (
                "rg_453_out_of_order",
                "NoPartyIDs(453) out-of-order (452 before 448)",
                "PartyRole(452) appears before delimiter PartyID(448)",
                vec![
                    (453, "1".into()),
                    (452, "1".into()),
                    (447, "D".into()),
                    (448, "P1".into()),
                ],
                false,
            ),
            (
                "rg_453_dup_entry",
                "NoPartyIDs(453) duplicate tag inside single entry",
                "PartyIDSource(447) duplicated within one group entry",
                vec![
                    (453, "1".into()),
                    (448, "P1".into()),
                    (447, "D".into()),
                    (447, "C".into()),
                    (452, "1".into()),
                ],
                false,
            ),
            (
                "rg_453_nested_802",
                "Nested NoPartySubIDs(802=5) with 0 sub-entries",
                "Nested repeating group claims 5 sub-entries but provides none",
                vec![
                    (453, "1".into()),
                    (448, "P1".into()),
                    (447, "D".into()),
                    (452, "1".into()),
                    (802, "5".into()),
                ],
                false,
            ),
        ];
        for (id, title, detail, extra, quick) in specs {
            let mut fields = self.base_app_msg();
            fields.extend(extra);
            let meta = CaseMeta::new(quick, id, title, detail);
            self.push_framed(Category::RepeatingGroups, msg_type, meta, fields, true);
        }
    }

    fn add_rg_client_legs(&mut self) {
        let sym = self.options.symbol.clone();
        let leg_cases: Vec<GroupCase<'_>> = vec![
            (
                "rg_555_high",
                "Multileg(AB) NoLegs(555=3) with 1 leg",
                "Declared 3 legs but only 1 leg entry provided",
                vec![
                    (555, "3".into()),
                    (600, sym.clone()),
                    (623, "1".into()),
                    (624, "1".into()),
                ],
                true,
            ),
            (
                "rg_555_zero",
                "Multileg(AB) NoLegs(555=0)",
                "Zero leg count on multileg order",
                vec![(555, "0".into())],
                false,
            ),
            (
                "rg_555_oom",
                "Multileg(AB) NoLegs(555=99999) OOM-bait",
                "Huge leg count with 1 entry",
                vec![
                    (555, "99999".into()),
                    (600, sym.clone()),
                    (623, "1".into()),
                    (624, "1".into()),
                ],
                false,
            ),
            (
                "rg_555_no_600",
                "Multileg(AB) NoLegs(555=1) missing delimiter LegSymbol(600)",
                "Leg entry omits delimiter tag 600",
                vec![(555, "1".into()), (623, "1".into()), (624, "1".into())],
                false,
            ),
            (
                "rg_555_neg_623",
                "Multileg(AB) negative LegRatioQty(623=-1)",
                "Leg entry has negative ratio quantity",
                vec![
                    (555, "1".into()),
                    (600, sym),
                    (623, "-1".into()),
                    (624, "1".into()),
                ],
                false,
            ),
        ];
        for (id, title, detail, legs, quick) in leg_cases {
            let mut fields = self.base_multileg();
            fields.retain(|(t, _)| !matches!(*t, 555 | 600 | 623 | 624));
            fields.extend(legs);
            let meta = CaseMeta::new(quick, id, title, detail);
            self.push_framed(Category::RepeatingGroups, "AB", meta, fields, true);
        }
    }

    fn add_rg_client_orders(&mut self) {
        let mut high_list = self.base_list();
        set_tag(&mut high_list, 73, "10");
        self.push_framed(
            Category::RepeatingGroups,
            "E",
            CaseMeta::new(
                true,
                "rg_73_high",
                "NewOrderList(E) NoOrders(73=10) with 1 order",
                "Declared 10 list orders with 1 entry",
            ),
            high_list,
            true,
        );

        let mut tot_mismatch = self.base_list();
        set_tag(&mut tot_mismatch, 68, "5");
        self.push_framed(
            Category::RepeatingGroups,
            "E",
            CaseMeta::new(
                false,
                "rg_73_68_mismatch",
                "NewOrderList(E) TotNoOrders(68=5) != NoOrders(73=1)",
                "Total orders count disagrees with NoOrders",
            ),
            tot_mismatch,
            true,
        );

        let mut missing_seq = self.base_list();
        remove_tag(&mut missing_seq, 67);
        self.push_framed(
            Category::RepeatingGroups,
            "E",
            CaseMeta::new(
                false,
                "rg_73_no_67",
                "NewOrderList(E) missing ListSeqNo(67)",
                "List order entry omits required tag 67",
            ),
            missing_seq,
            true,
        );
    }

    fn add_rg_client_sec_alt(&mut self) {
        let mut mismatch_fields = self.base_new_order();
        mismatch_fields.extend([
            (454, "4".into()),
            (455, "US0378331005".into()),
            (456, "4".into()),
        ]);
        self.push_framed(
            Category::RepeatingGroups,
            "D",
            CaseMeta::new(
                false,
                "rg_454_mismatch",
                "NoSecurityAltID(454=4) with 1 entry",
                "SecurityAltID count mismatch on 35=D",
            ),
            mismatch_fields,
            true,
        );

        let mut orphan_fields = self.base_new_order();
        orphan_fields.extend([(455, "US0378331005".into()), (456, "4".into())]);
        self.push_framed(
            Category::RepeatingGroups,
            "D",
            CaseMeta::new(
                false,
                "rg_454_orphan",
                "Orphan SecurityAltID(455) without NoSecurityAltID(454)",
                "Member tag 455 sent without count tag 454",
            ),
            orphan_fields,
            true,
        );
    }

    fn add_rg_venue_contra(&mut self) {
        let contra_specs: Vec<GroupCase<'_>> = vec![
            (
                "rg_382_high",
                "NoContraBrokers(382=5) with 1 entry",
                "Declared 5 contra brokers but only 1 entry provided",
                vec![
                    (382, "5".into()),
                    (375, "CONTRA1".into()),
                    (337, "TRD1".into()),
                    (437, "100".into()),
                ],
                true,
            ),
            (
                "rg_382_low",
                "NoContraBrokers(382=1) with 3 entries",
                "Declared 1 contra broker but 3 entries present",
                vec![
                    (382, "1".into()),
                    (375, "C1".into()),
                    (337, "T1".into()),
                    (375, "C2".into()),
                    (337, "T2".into()),
                    (375, "C3".into()),
                    (337, "T3".into()),
                ],
                false,
            ),
            (
                "rg_382_zero",
                "NoContraBrokers(382=0)",
                "Zero count for NoContraBrokers",
                vec![(382, "0".into())],
                false,
            ),
            (
                "rg_382_oom",
                "NoContraBrokers(382=999999) OOM-bait",
                "Huge contra-broker count with 1 entry",
                vec![
                    (382, "999999".into()),
                    (375, "CONTRA1".into()),
                    (337, "TRD1".into()),
                ],
                true,
            ),
            (
                "rg_382_no_delim",
                "NoContraBrokers(382=1) missing delimiter ContraBroker(375)",
                "ContraBroker group entry omits delimiter tag 375",
                vec![(382, "1".into()), (337, "TRD1".into()), (437, "100".into())],
                false,
            ),
        ];
        for (id, title, detail, extra, quick) in contra_specs {
            let mut fields = self.base_exec_report();
            fields.extend(extra);
            let meta = CaseMeta::new(quick, id, title, detail);
            self.push_framed(Category::RepeatingGroups, "8", meta, fields, true);
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Category::SemanticState
// ---------------------------------------------------------------------------

impl Builder<'_> {
    fn add_semantic_state(&mut self) {
        match self.options.side {
            Side::Client => {
                self.add_ss_client_price_stop();
                self.add_ss_client_gtd_and_qty();
                self.add_ss_client_sec_and_cash();
                self.add_ss_client_dup_and_cancel();
                self.add_ss_client_replace_status_mass();
            }
            Side::Venue => {
                self.add_ss_venue_status_clashes();
                self.add_ss_venue_qty_math();
                self.add_ss_venue_unsolicited();
                self.add_ss_venue_cxlrej_and_dup_exec();
            }
        }
    }

    fn add_ss_client_price_stop(&mut self) {
        let mut limit_no_px = self.base_new_order();
        remove_tag(&mut limit_no_px, 44);
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                true,
                "ss_limit_no_price",
                "Limit order (40=2) without Price (44)",
                "Limit order missing mandatory price",
            ),
            limit_no_px,
            true,
        );

        let mut mkt_neg_px = self.base_new_order();
        set_tag(&mut mkt_neg_px, 40, "1");
        set_tag(&mut mkt_neg_px, 44, "-10.00");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_market_neg_price",
                "Market order (40=1) with negative Price (44=-10.00)",
                "Market order with invalid negative price",
            ),
            mkt_neg_px,
            true,
        );

        let mut stop_no_99 = self.base_new_order();
        set_tag(&mut stop_no_99, 40, "3");
        remove_tag(&mut stop_no_99, 44);
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_stop_no_stoppx",
                "Stop order (40=3) without StopPx (99)",
                "Stop order omits mandatory tag 99",
            ),
            stop_no_99,
            true,
        );

        let mut stplmt_no_px = self.base_new_order();
        set_tag(&mut stplmt_no_px, 40, "4");
        remove_tag(&mut stplmt_no_px, 44);
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_stoplimit_no_prices",
                "StopLimit order (40=4) without Price(44) and StopPx(99)",
                "StopLimit omits both 44 and 99",
            ),
            stplmt_no_px,
            true,
        );
    }

    fn add_ss_client_gtd_and_qty(&mut self) {
        let mut gtd_no_exp = self.base_new_order();
        set_tag(&mut gtd_no_exp, 59, "6");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_gtd_no_expire",
                "GTD order (59=6) without ExpireDate(432) or ExpireTime(126)",
                "Good-Till-Date order omits expiry",
            ),
            gtd_no_exp,
            true,
        );

        let mut gtd_expired = self.base_new_order();
        set_tag(&mut gtd_expired, 59, "6");
        set_tag(&mut gtd_expired, 432, "20200101");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_gtd_expired",
                "Expired GTD order (59=6, 432=20200101)",
                "ExpireDate is years in the past",
            ),
            gtd_expired,
            true,
        );

        let mut min_gt = self.base_new_order();
        set_tag(&mut min_gt, 110, "500");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                true,
                "ss_minqty_gt_qty",
                "MinQty(110=500) > OrderQty(38=100)",
                "Minimum fill quantity exceeds order quantity",
            ),
            min_gt,
            true,
        );

        let mut maxf_gt = self.base_new_order();
        set_tag(&mut maxf_gt, 111, "250");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_maxfloor_gt_qty",
                "MaxFloor(111=250) > OrderQty(38=100)",
                "Reserve floor exceeds order quantity",
            ),
            maxf_gt,
            true,
        );
    }

    fn add_ss_client_sec_and_cash(&mut self) {
        let mut secid_only = self.base_new_order();
        set_tag(&mut secid_only, 48, "037833100");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_secid_no_src",
                "SecurityID(48) without SecurityIDSource(22)",
                "Tag 48 supplied without companion tag 22",
            ),
            secid_only,
            true,
        );

        let mut src_only = self.base_new_order();
        set_tag(&mut src_only, 22, "1");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_secsrc_no_id",
                "SecurityIDSource(22) without SecurityID(48)",
                "Tag 22 supplied without companion tag 48",
            ),
            src_only,
            true,
        );

        let mut qty_cash = self.base_new_order();
        set_tag(&mut qty_cash, 152, "50000");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                false,
                "ss_qty_cash_conflict",
                "OrderQty(38) and CashOrderQty(152) both specified",
                "Mutually exclusive quantity fields 38 and 152",
            ),
            qty_cash,
            true,
        );
    }

    fn add_ss_client_dup_and_cancel(&mut self) {
        let dup_id = "FZ-DUP-CLORD-1";
        let mut first = self.base_new_order();
        set_tag(&mut first, 11, dup_id);
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                true,
                "ss_dup_clordid_1",
                "Duplicate ClOrdID seed order (11=FZ-DUP-CLORD-1)",
                "Seed order before duplicate ClOrdID collision",
            ),
            first,
            false,
        );

        let mut second = self.base_new_order();
        set_tag(&mut second, 11, dup_id);
        set_tag(&mut second, 55, self.alt_symbol());
        set_tag(&mut second, 38, "250");
        self.push_framed(
            Category::SemanticState,
            "D",
            CaseMeta::new(
                true,
                "ss_dup_clordid_2",
                "Duplicate ClOrdID collision (different symbol/qty)",
                "Reuses active ClOrdID with conflicting symbol and qty",
            ),
            second,
            true,
        );

        let mut cxl_unk = self.base_cancel();
        set_tag(&mut cxl_unk, 41, "NONEXISTENT-ORIG-CXL");
        self.push_framed(
            Category::SemanticState,
            "F",
            CaseMeta::new(
                true,
                "ss_cancel_unknown",
                "Cancel(35=F) for unknown OrigClOrdID(41)",
                "Canceling an order ID that never existed",
            ),
            cxl_unk,
            true,
        );

        let mut rpl_unk = self.base_replace();
        set_tag(&mut rpl_unk, 41, "NONEXISTENT-ORIG-RPL");
        self.push_framed(
            Category::SemanticState,
            "G",
            CaseMeta::new(
                false,
                "ss_replace_unknown",
                "Replace(35=G) for unknown OrigClOrdID(41)",
                "Replacing an order ID that never existed",
            ),
            rpl_unk,
            true,
        );
    }

    #[allow(clippy::too_many_lines)]
    fn add_ss_client_replace_status_mass(&mut self) {
        let orig_clord = "FZ-DUP-CLORD-1";
        let mut rpl_self = self.base_replace();
        set_tag(&mut rpl_self, 11, "FZ-SELF-REF-1");
        set_tag(&mut rpl_self, 41, "FZ-SELF-REF-1");
        self.push_framed(
            Category::SemanticState,
            "G",
            CaseMeta::new(
                true,
                "ss_replace_self_ref",
                "Replace(35=G) self-referencing (11 == 41)",
                "ClOrdID equals OrigClOrdID on replace",
            ),
            rpl_self,
            true,
        );

        let mut rpl_flip = self.base_replace();
        set_tag(&mut rpl_flip, 41, orig_clord);
        set_tag(&mut rpl_flip, 54, "2");
        self.push_framed(
            Category::SemanticState,
            "G",
            CaseMeta::new(
                false,
                "ss_replace_side_flip",
                "Replace(35=G) attempting illegal Side flip (54=2)",
                "Changes Side from Buy to Sell on live order",
            ),
            rpl_flip,
            true,
        );

        let mut rpl_zero = self.base_replace();
        set_tag(&mut rpl_zero, 41, orig_clord);
        set_tag(&mut rpl_zero, 38, "0");
        self.push_framed(
            Category::SemanticState,
            "G",
            CaseMeta::new(
                false,
                "ss_replace_zero_qty",
                "Replace(35=G) with zero OrderQty(38=0)",
                "Attempt to replace order down to zero quantity",
            ),
            rpl_zero,
            true,
        );

        let mut sts_unk = self.base_status();
        set_tag(&mut sts_unk, 11, "NONEXISTENT-STATUS-1");
        self.push_framed(
            Category::SemanticState,
            "H",
            CaseMeta::new(
                false,
                "ss_status_unknown",
                "OrderStatusRequest(35=H) for unknown ClOrdID",
                "Querying status of an unknown order",
            ),
            sts_unk,
            false,
        );

        let mut mc_bad = self.base_mass_cancel();
        set_tag(&mut mc_bad, 530, "9");
        self.push_framed(
            Category::SemanticState,
            "q",
            CaseMeta::new(
                false,
                "ss_mass_cancel_bad_530",
                "OrderMassCancelRequest(35=q) invalid 530=9",
                "Unsupported MassCancelRequestType 530=9",
            ),
            mc_bad,
            true,
        );
    }

    fn add_ss_venue_status_clashes(&mut self) {
        let mut new_filled = self.base_exec_report();
        set_tag(&mut new_filled, 150, "0");
        set_tag(&mut new_filled, 39, "2");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_er_new_filled_clash",
                "ExecReport(8) New(150=0) with Filled(39=2)",
                "Contradictory ExecType and OrdStatus",
            ),
            new_filled,
            true,
        );

        let mut trade_new = self.base_exec_report();
        set_tag(&mut trade_new, 150, "F");
        set_tag(&mut trade_new, 39, "0");
        set_tag(&mut trade_new, 32, "50");
        set_tag(&mut trade_new, 31, "150.00");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_trade_new_clash",
                "ExecReport(8) Trade(150=F) with New(39=0)",
                "Trade execution claiming New status",
            ),
            trade_new,
            true,
        );

        let mut cxld_filled = self.base_exec_report();
        set_tag(&mut cxld_filled, 150, "4");
        set_tag(&mut cxld_filled, 39, "2");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_cxld_filled_clash",
                "ExecReport(8) Canceled(150=4) with Filled(39=2)",
                "Cancel report claiming Filled status",
            ),
            cxld_filled,
            true,
        );
    }

    fn add_ss_venue_qty_math(&mut self) {
        let mut qty_mis = self.base_exec_report();
        set_tag(&mut qty_mis, 38, "100");
        set_tag(&mut qty_mis, 14, "40");
        set_tag(&mut qty_mis, 151, "90");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_er_qty_mismatch",
                "ExecReport(8) 14 + 151 != 38",
                "CumQty(40) + LeavesQty(90) != OrderQty(100)",
            ),
            qty_mis,
            true,
        );

        let mut overfill = self.base_exec_report();
        set_tag(&mut overfill, 150, "F");
        set_tag(&mut overfill, 39, "2");
        set_tag(&mut overfill, 38, "100");
        set_tag(&mut overfill, 32, "200");
        set_tag(&mut overfill, 14, "200");
        set_tag(&mut overfill, 151, "-100");
        set_tag(&mut overfill, 31, "150.00");
        set_tag(&mut overfill, 6, "150.00");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_er_overfill",
                "ExecReport(8) Overfill (14=200, 38=100, 151=-100)",
                "Cumulative filled qty exceeds order qty",
            ),
            overfill,
            true,
        );

        let mut neg_leaves = self.base_exec_report();
        set_tag(&mut neg_leaves, 151, "-5");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_neg_leaves",
                "ExecReport(8) negative LeavesQty(151=-5)",
                "Negative remaining open quantity",
            ),
            neg_leaves,
            true,
        );

        let mut neg_last = self.base_exec_report();
        set_tag(&mut neg_last, 32, "-10");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_neg_lastqty",
                "ExecReport(8) negative LastQty(32=-10)",
                "Negative fill quantity on execution report",
            ),
            neg_last,
            true,
        );
    }

    fn add_ss_venue_unsolicited(&mut self) {
        let mut rpld = self.base_exec_report();
        set_tag(&mut rpld, 150, "5");
        set_tag(&mut rpld, 39, "5");
        set_tag(&mut rpld, 11, "UNKNOWN-RPL-CLORD");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_unsolicited_rpld",
                "Unsolicited Replaced(150=5) for unknown ClOrdID",
                "Replace confirmation for nonexistent order",
            ),
            rpld,
            true,
        );

        let mut cxld = self.base_exec_report();
        set_tag(&mut cxld, 150, "4");
        set_tag(&mut cxld, 39, "4");
        set_tag(&mut cxld, 11, "UNKNOWN-CXL-CLORD");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                false,
                "ss_er_unsolicited_cxld",
                "Unsolicited Canceled(150=4) for unknown ClOrdID",
                "Cancel confirmation for nonexistent order",
            ),
            cxld,
            true,
        );

        let mut bust = self.base_exec_report();
        set_tag(&mut bust, 150, "H");
        set_tag(&mut bust, 19, "UNKNOWN-EXEC-REF-1");
        set_tag(&mut bust, 11, "UNKNOWN-BUST-CLORD");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_er_trade_cancel_unknown",
                "Unsolicited TradeCancel(150=H) for unknown ExecRefID(19)",
                "Trade bust referencing unknown execution ID",
            ),
            bust,
            true,
        );
    }

    fn add_ss_venue_cxlrej_and_dup_exec(&mut self) {
        let mut crj_unk = self.base_cancel_reject();
        set_tag(&mut crj_unk, 11, "UNKNOWN-CRJ-1");
        set_tag(&mut crj_unk, 41, "UNKNOWN-ORIG-1");
        self.push_framed(
            Category::SemanticState,
            "9",
            CaseMeta::new(
                false,
                "ss_cxlrej_unknown_order",
                "CancelReject(35=9) for unknown order",
                "OrderCancelReject for nonexistent ClOrdID/OrigClOrdID",
            ),
            crj_unk,
            true,
        );

        let mut crj_bad = self.base_cancel_reject();
        set_tag(&mut crj_bad, 434, "9");
        self.push_framed(
            Category::SemanticState,
            "9",
            CaseMeta::new(
                false,
                "ss_cxlrej_bad_434",
                "CancelReject(35=9) invalid CxlRejResponseTo(434=9)",
                "Out-of-range CxlRejResponseTo 434=9",
            ),
            crj_bad,
            true,
        );

        let dup_exec = "FZ-DUP-EXEC-1";
        let mut first_exec = self.base_exec_report();
        set_tag(&mut first_exec, 17, dup_exec);
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_dup_execid_1",
                "Duplicate ExecID seed report (17=FZ-DUP-EXEC-1)",
                "First ExecutionReport establishing ExecID",
            ),
            first_exec,
            false,
        );

        let mut second_exec = self.base_exec_report();
        set_tag(&mut second_exec, 17, dup_exec);
        set_tag(&mut second_exec, 32, "50");
        set_tag(&mut second_exec, 14, "50");
        set_tag(&mut second_exec, 151, "50");
        self.push_framed(
            Category::SemanticState,
            "8",
            CaseMeta::new(
                true,
                "ss_dup_execid_2",
                "Duplicate ExecID collision (17=FZ-DUP-EXEC-1)",
                "Second ExecutionReport reusing ExecID with new fill",
            ),
            second_exec,
            true,
        );
    }
}
