#![allow(clippy::unwrap_used)]

use super::*;
use crate::model::inspect::{FieldNode, build_blotter, decode_tree, entry_badge};
use crate::model::raw::{RawFixAnalysis, RawFixOptions, analyze_raw_fix, build_raw_application};
use crate::store::{Direction, Entry};
use fix_codec::UtcMillis;

/// A made-up venue that uses standard tags and message types for other purposes.
pub(crate) const VENUE: &str = include_str!("../../tests/support/venue.xml");

pub(crate) fn venue() -> SessionDictionary {
    SessionDictionary::load(Version::Fix44, "venue.xml", VENUE).unwrap()
}

fn rejected(xml: &str) -> String {
    SessionDictionary::load(Version::Fix44, "venue.xml", xml)
        .unwrap_err()
        .to_string()
}

fn analyze(input: &str, options: &RawFixOptions) -> RawFixAnalysis {
    analyze_raw_fix(venue().dialect(), "A", "B", input, options)
}

const INSTRUCTION: &str =
    "35=D|11=B7|54=2|55=2330|38=1000|95=T01|96=Taipei|453=2|448=H1|447=812|448=H2";

#[test]
fn a_venue_dictionary_replaces_the_names_types_and_rules() {
    let dialect = venue().dialect();
    let dict = dialect.dictionary();
    assert!(dialect.is_custom());
    assert_eq!(dict.message("D").unwrap().name, "SettlementInstruction");
    assert_eq!(dict.message("U1").unwrap().name, "SettlementAnswer");
    assert_eq!(dict.field(54).unwrap().name, "TransferType");
    assert!(dict.field(44).is_none(), "a standard field must not stay");
    assert!(dict.message("F").is_none());
    assert!(!dialect.keeps_field(54));
    assert!(dialect.keeps_field(49));

    // The fields of the Security component are fields of the message.
    let body = &dict.message("D").unwrap().body;
    assert_eq!(body.required, [11, 38, 54, 55]);
    assert_eq!(body.groups[0].count_tag, 453);
}

#[test]
fn the_same_xml_is_loaded_once() {
    let (first, second) = (venue(), venue());
    assert!(std::ptr::eq(first.custom, second.custom));
    let stored = SessionDictionary::stored(
        Version::Fix44,
        "renamed.xml".into(),
        first.digest().into(),
        || panic!("the dictionary is already loaded"),
    )
    .unwrap();
    assert_eq!(stored.name(), "renamed.xml");
    assert!(std::ptr::eq(first.custom, stored.custom));
}

#[test]
fn a_dictionary_that_breaks_the_session_layer_is_rejected() {
    assert!(rejected("<fix").starts_with("Dictionary: "));
    let bad = |from: &str, to: &str| {
        assert!(VENUE.contains(from), "{from}");
        rejected(&VENUE.replace(from, to))
    };
    let error = bad("    <field name=\"SendingTime\" required=\"Y\"/>\n", "");
    assert!(error.contains("no SendingTime (52)"), "{error}");
    let error = bad(
        "name=\"PossDupFlag\" type=\"BOOLEAN\"",
        "name=\"PossDupFlag\" type=\"STRING\"",
    );
    assert!(
        error.contains("tag 43 must have the type BOOLEAN"),
        "{error}"
    );
    let error = bad("msgtype=\"A\"", "msgtype=\"UA\"");
    assert!(error.contains("Logon (A) is missing"), "{error}");
    let error = bad("msgtype=\"U1\"", "msgtype=\"U-1\"");
    assert!(error.contains("U-1"), "{error}");
    assert!(
        SessionDictionary::load(Version::Fix42, "venue.xml", VENUE).is_err(),
        "a FIX 4.4 dictionary is not for a FIX 4.2 session"
    );
    assert!(SessionDictionary::load(Version::Fix44, " ", VENUE).is_err());
    assert!(rejected(&" ".repeat(XML_MAX + 1)).contains("larger than 4 MiB"));
}

#[test]
fn raw_fix_uses_the_venue_rules() {
    let options = RawFixOptions::default();
    let good = analyze(INSTRUCTION, &options);
    assert!(good.can_send, "{:?}", good.issues);
    assert_eq!(good.msg_name.as_deref(), Some("SettlementInstruction"));
    let branch = good.fields.iter().find(|field| field.tag == 95).unwrap();
    assert_eq!(branch.name, "BranchCode");

    // Tag 44 is Price in the standard dictionary. This venue does not have it.
    let extra = analyze(&format!("{INSTRUCTION}|44=10"), &options);
    assert_eq!((good.warning_count, extra.warning_count), (0, 1));
    // BatchNo is required, and 3 is not a TransferType.
    assert!(!analyze("35=D|54=2|55=2330|38=1000", &options).can_send);
    assert!(!analyze("35=D|11=B7|54=3|55=2330|38=1000", &options).can_send);
    // A message that the venue does not have is a warning too, also when it is standard.
    let cancel = analyze("35=F|11=B7", &options);
    assert_eq!(cancel.msg_name, None);
    assert!(cancel.warning_count > 0, "{:?}", cancel.issues);
}

#[test]
fn raw_fix_does_not_fill_tags_that_have_another_purpose() {
    let options = RawFixOptions {
        auto_cl_ord_id: true,
        auto_transact_time: true,
        ..RawFixOptions::default()
    };
    let input = "35=D|11=B7|54=2|60=20260102-05:30:00|55=2330|38=1000|50=P9";
    let message = build_raw_application(
        venue().dialect(),
        "A",
        "B",
        input,
        &options,
        UtcMillis(1_700_000_000_000),
    )
    .unwrap();
    let preview = analyze(input, &options).wire_preview;
    for value in ["11=B7", "60=20260102-05:30:00", "50=P9"] {
        assert!(preview.contains(value), "{preview}");
    }
    assert_eq!(message.kind, "D");
}

fn frame(body: &str) -> Vec<u8> {
    let body = format!("{body}|").replace('|', "\u{1}");
    let head = format!("8=FIX.4.4\u{1}9={}\u{1}{body}", body.len());
    let sum = head.bytes().fold(0u8, u8::wrapping_add);
    format!("{head}10={sum:03}\u{1}").into_bytes()
}

fn row(kind: &str, body: &str) -> Entry {
    let mut row = crate::model::inspect::tests::entry(1, 0, Direction::Received, kind, &[]);
    row.raw = frame(&format!(
        "35={kind}|49=A|56=B|34=2|52=20260102-05:30:00.000|{body}"
    ));
    row
}

#[test]
fn received_messages_are_read_with_the_venue_meaning() {
    let dialect = venue().dialect();
    let body = INSTRUCTION.strip_prefix("35=D|").unwrap();
    let row = row("D", body);
    // The standard decoder takes 95 as the length of the data in 96.
    assert!(decode_tree(Version::Fix44, &row.raw, None).is_none());

    let tree = decode_tree(dialect, &row.raw, None).unwrap();
    let scalar = |wanted: u32| {
        tree.iter().find_map(|node| match node {
            FieldNode::Scalar {
                tag, name, value, ..
            } if *tag == wanted => Some((*name, value.as_str())),
            _ => None,
        })
    };
    assert_eq!(scalar(95), Some(("BranchCode", "T01")));
    let (name, value) = scalar(54).unwrap();
    assert_eq!(name, "TransferType");
    assert!(value.to_lowercase().contains("receipt"), "{value}");
    assert!(tree.iter().any(|node| matches!(
        node,
        FieldNode::Group { count_tag: 453, name: "NoHolders", entries, .. } if entries.len() == 2
    )));
}

#[test]
fn a_venue_message_is_never_shown_as_an_order_or_a_reject() {
    let dialect = venue().dialect();
    assert!(!dialect.standard_orders());
    let error = dialect.require_standard_orders().unwrap_err().to_string();
    assert!(error.contains("Raw FIX"), "{error}");
    let rows = [
        row("D", "11=B7|54=2|55=2330|38=1000"),
        // OrdStatus 8 is Rejected in the standard dictionary.
        row("8", "55=2330|38=1000|39=8"),
    ];
    assert!(!build_blotter(Version::Fix44, &rows).is_empty());
    assert!(build_blotter(dialect, &rows).is_empty());
    assert!(entry_badge(Version::Fix44, &rows[1]).is_some());
    assert_eq!(entry_badge(dialect, &rows[1]), None);
}

/// A dictionary that only adds to the standard one keeps the order features.
#[test]
fn order_features_stay_only_when_the_order_fields_keep_their_meaning() {
    let field = |number: u32, name: &str| {
        format!("<field number=\"{number}\" name=\"{name}\" type=\"STRING\"/>")
    };
    let xml = |changes: &[(&str, &str)]| {
        let mut xml = VENUE.to_owned();
        for (from, to) in [
            ("SettlementInstruction", "NewOrderSingle"),
            ("PositionReport", "ExecutionReport"),
            ("BatchNo", "ClOrdID"),
            ("SecurityNo", "Symbol"),
            ("UnitCount", "OrderQty"),
            ("ResultCode", "OrdStatus"),
            ("CutoffTime", "TransactTime"),
            ("TransferType", "Side"),
            ("DELIVERY", "BUY"),
            ("RECEIPT", "SELL"),
        ]
        .iter()
        .chain(changes)
        {
            assert!(xml.contains(from), "{from}");
            xml = xml.replace(from, to);
        }
        xml
    };
    let orders = |xml: &str| {
        SessionDictionary::load(Version::Fix44, "x.xml", xml)
            .unwrap()
            .dialect()
            .standard_orders()
    };
    assert!(orders(&xml(&[])));
    assert!(!orders(&xml(&[
        ("\"BUY\"", "\"SELL2\""),
        ("\"SELL\"", "\"BUY\"")
    ])));
    assert!(!orders(&xml(&[("OrderQty", "CashAmount")])));
    assert!(!orders(&xml(&[("ExecutionReport", "PositionReport")])));
    assert!(!orders(&xml(&[("msgtype=\"U1\"", "msgtype=\"AB\"")])));
    // LastPx must not be another price.
    let price = format!("</fields>\n{}", "");
    assert!(!orders(&xml(&[]).replace(
        &price,
        &format!("{}</fields>\n", field(31, "FeeRate"))
    )));
    assert!(orders(&xml(&[]).replace(
        &price,
        &format!("{}</fields>\n", field(31, "LastPx"))
    )));
}

/// The conformance analysis finds the rules of a recording by its digest.
#[test]
fn the_rules_come_from_the_loaded_dictionary() {
    let dictionary = venue();
    let rules = dictionary.dialect().rules();
    assert_eq!(rules.digest(), dictionary.digest());
    assert_ne!(
        rules.digest(),
        Dialect::from(Version::Fix44).rules().digest()
    );
}
