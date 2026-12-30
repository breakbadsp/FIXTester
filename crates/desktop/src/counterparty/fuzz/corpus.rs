//! Typed hostile value banks and FIX tag taxonomy for negative & fuzz testing.

/// FIX field semantic kind used to pick type-targeted hostile values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ValueKind {
    Qty,
    Price,
    Int,
    Enum,
    Date,
    Timestamp,
    Identifier,
    Text,
}

/// Hostile values for quantity tags (`38`, `32`, `14`, `151`, `110`, `111`, `152`, `623`).
pub(super) const HOSTILE_QTY: &[(&str, &str)] = &[
    ("zero", "0"),
    ("negative", "-100"),
    ("negative_one", "-1"),
    ("tiny_decimal", "0.0000000001"),
    ("fractional", "100.5"),
    ("i64_overflow", "9223372036854775808"),
    ("huge_digits", "99999999999999999999999"),
    ("scientific", "1e18"),
    ("nan", "NaN"),
    ("infinity", "Infinity"),
    ("alpha", "ABC"),
    ("double_dot", "100.1.2"),
    ("plus_sign", "+100"),
    ("padded_spaces", " 100 "),
    ("empty", ""),
];

/// Hostile values for price tags (`44`, `99`, `31`, `6`, `211`, `664`).
pub(super) const HOSTILE_PRICE: &[(&str, &str)] = &[
    ("zero", "0"),
    ("negative_cent", "-0.01"),
    ("negative_large", "-999999.99"),
    ("tiny_precision", "0.000000000001"),
    ("huge_price", "999999999999.999999"),
    ("scientific_small", "1e-12"),
    ("scientific_overflow", "1e308"),
    ("nan", "NaN"),
    ("inf", "Inf"),
    ("alpha", "FREE"),
    ("currency_symbol", "$100.00"),
    ("comma_decimal", "100,50"),
    ("double_dot", "12..34"),
    ("empty", ""),
];

/// Hostile values for integer / sequence / group-count tags (`34`, `7`, `16`, `36`, `45`, `108`, `453`, `555`, `73`).
pub(super) const HOSTILE_INT: &[(&str, &str)] = &[
    ("zero", "0"),
    ("negative", "-1"),
    ("negative_large", "-2147483649"),
    ("i32_overflow", "2147483648"),
    ("huge_count", "999999"),
    ("u64_overflow", "99999999999999999999999"),
    ("decimal", "1.5"),
    ("alpha", "TWO"),
    ("empty", ""),
];

/// Hostile values for enum tags (`54`, `40`, `59`, `21`, `22`, `18`, `39`, `150`, `20`, `102`, `103`, `434`, `167`, `528`, `530`).
pub(super) const HOSTILE_ENUM: &[(&str, &str)] = &[
    ("out_of_range_z", "Z"),
    ("out_of_range_9", "9"),
    ("negative", "-1"),
    ("double_zero", "00"),
    ("multi_digit", "99"),
    ("lowercase", "f"),
    ("word", "INVALID"),
    ("punctuation", "?"),
    ("space", " "),
    ("empty", ""),
];

/// Hostile values for LocalMktDate tags (`432`, `64`, `75`, `541`).
pub(super) const HOSTILE_DATE: &[(&str, &str)] = &[
    ("impossible_leap", "20260229"),
    ("month_13", "20261301"),
    ("day_zero", "20260100"),
    ("past_date", "19700101"),
    ("far_future", "99991231"),
    ("iso_dashes", "2026-01-01"),
    ("alpha", "TODAY"),
    ("short", "2026"),
    ("empty", ""),
];

/// Hostile values for UTCTimestamp tags (`52`, `60`, `126`, `122`).
pub(super) const HOSTILE_TIMESTAMP: &[(&str, &str)] = &[
    ("impossible_leap", "20260229-12:00:00.000"),
    ("impossible_time", "20260115-25:61:61.999"),
    ("month_13", "20261301-00:00:00.000"),
    ("epoch_old", "19700101-00:00:00.000"),
    ("far_future", "99991231-23:59:59.999"),
    ("iso8601", "2026-01-01T00:00:00Z"),
    ("alpha", "NOTATIME"),
    ("empty", ""),
];

/// Hostile values for identifiers and string fields (`11`, `41`, `37`, `17`, `19`, `55`, `48`, `1`, `58`, `448`).
pub(super) const HOSTILE_STRING: &[(&str, &str)] = &[
    ("empty", ""),
    ("whitespace", "   "),
    ("sqli", "' OR 1=1;--"),
    ("format_str", "%s%s%n%x"),
    ("xss", "<script>alert(1)</script>"),
    ("json_payload", "{\"order\":1}"),
    ("path_traversal", "../../etc/passwd"),
    ("equals_inside", "A=B=C=D"),
    ("special_chars", "SYM|;\\\"'`$*"),
    ("utf8_emoji", "AAPL\u{1F680}"),
    ("crlf_inject", "TXT\r\n8=FIX.4.4"),
];

/// Representative standard FIX tags used by the random tag-soup fuzzer.
pub(super) const RANDOM_TAG_POOL: &[(u32, ValueKind)] = &[
    (1, ValueKind::Identifier),
    (6, ValueKind::Price),
    (11, ValueKind::Identifier),
    (14, ValueKind::Qty),
    (15, ValueKind::Identifier),
    (17, ValueKind::Identifier),
    (18, ValueKind::Enum),
    (19, ValueKind::Identifier),
    (20, ValueKind::Enum),
    (21, ValueKind::Enum),
    (22, ValueKind::Enum),
    (31, ValueKind::Price),
    (32, ValueKind::Qty),
    (37, ValueKind::Identifier),
    (38, ValueKind::Qty),
    (39, ValueKind::Enum),
    (40, ValueKind::Enum),
    (41, ValueKind::Identifier),
    (44, ValueKind::Price),
    (47, ValueKind::Enum),
    (48, ValueKind::Identifier),
    (54, ValueKind::Enum),
    (55, ValueKind::Identifier),
    (58, ValueKind::Text),
    (59, ValueKind::Enum),
    (60, ValueKind::Timestamp),
    (63, ValueKind::Enum),
    (64, ValueKind::Date),
    (75, ValueKind::Date),
    (99, ValueKind::Price),
    (100, ValueKind::Identifier),
    (102, ValueKind::Enum),
    (103, ValueKind::Enum),
    (109, ValueKind::Identifier),
    (110, ValueKind::Qty),
    (111, ValueKind::Qty),
    (114, ValueKind::Enum),
    (126, ValueKind::Timestamp),
    (150, ValueKind::Enum),
    (151, ValueKind::Qty),
    (152, ValueKind::Qty),
    (167, ValueKind::Enum),
    (200, ValueKind::Date),
    (207, ValueKind::Identifier),
    (211, ValueKind::Price),
    (375, ValueKind::Identifier),
    (432, ValueKind::Date),
    (434, ValueKind::Enum),
    (528, ValueKind::Enum),
    (530, ValueKind::Enum),
    (541, ValueKind::Date),
    (583, ValueKind::Identifier),
];

/// Returns the hostile value corpus for a `ValueKind`.
pub(super) const fn bank_for(kind: ValueKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        ValueKind::Qty => HOSTILE_QTY,
        ValueKind::Price => HOSTILE_PRICE,
        ValueKind::Int => HOSTILE_INT,
        ValueKind::Enum => HOSTILE_ENUM,
        ValueKind::Date => HOSTILE_DATE,
        ValueKind::Timestamp => HOSTILE_TIMESTAMP,
        ValueKind::Identifier | ValueKind::Text => HOSTILE_STRING,
    }
}

/// Maps a FIX tag number to its semantic `ValueKind` for targeted mutation.
pub(super) const fn kind_for_tag(tag: u32) -> ValueKind {
    match tag {
        14 | 32 | 38 | 110 | 111 | 151 | 152 | 623 => ValueKind::Qty,
        6 | 31 | 44 | 99 | 211 | 664 => ValueKind::Price,
        7 | 16 | 34 | 36 | 45 | 67 | 68 | 73 | 78 | 108 | 453 | 454 | 555 | 802 => ValueKind::Int,
        18 | 20 | 21 | 22 | 39 | 40 | 47 | 54 | 59 | 63 | 102 | 103 | 114 | 150 | 167 | 434
        | 447 | 452 | 528 | 530 | 624 => ValueKind::Enum,
        64 | 75 | 200 | 432 | 541 => ValueKind::Date,
        52 | 60 | 122 | 126 => ValueKind::Timestamp,
        58 => ValueKind::Text,
        _ => ValueKind::Identifier,
    }
}

/// Produces an oversized ASCII string of `len` bytes for length-boundary testing.
pub(super) fn long_string(prefix: &str, len: usize) -> String {
    let mut s = String::with_capacity(len);
    s.push_str(prefix);
    while s.len() < len {
        s.push('X');
    }
    s.truncate(len);
    s
}
