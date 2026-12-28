#![allow(clippy::unwrap_used)]

use super::*;
use crate::counterparty::oms::Msg;
use crate::model::Application;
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

pub(crate) fn frame(body: &str) -> Vec<u8> {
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
            ("NO_POSITION", "REJECTED"),
            ("ACCEPTED", "NEW"),
            ("NoHolders", "NoPartyIDs"),
            ("HolderAccount", "PartyID"),
            ("HolderBank", "PartyIDSource"),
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
    // The customer field of the order form sends the Parties group.
    let holders = [("NoPartyIDs", "NoHolders")];
    assert!(!orders(&xml(&holders)));
    assert!(orders(&xml(&[])));
    assert!(!orders(&xml(&[
        ("\"BUY\"", "\"SELL2\""),
        ("\"SELL\"", "\"BUY\"")
    ])));
    assert!(!orders(&xml(&[("OrderQty", "CashAmount")])));
    assert!(!orders(&xml(&[("ExecutionReport", "PositionReport")])));
    // The order list form sends 35=E, and the reply actions answer 35=H.
    for kind in ["E", "H"] {
        let own = format!("msgtype=\"{kind}\"");
        assert!(!orders(&xml(&[("msgtype=\"U1\"", &own)])), "35={kind}");
    }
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

/// The wording of a description can differ, but a code must not take the meaning of another code.
#[test]
fn order_codes_must_keep_their_meaning() {
    let standard = Version::Fix44.dictionary();
    let same = |number: u32, codes: &'static [(&str, &str)]| {
        let known = standard.field(number).unwrap();
        let values: Vec<_> = codes
            .iter()
            .map(|(value, name)| EnumValue { value, name })
            .collect();
        let ours = FieldDef {
            tag: number,
            name: known.name,
            ty: known.ty,
            values: list(values),
        };
        same_values(&ours, known)
    };
    assert!(same(
        40,
        &[("1", "MARKET"), ("2", "LIMIT"), ("X", "AUCTION")]
    ));
    assert!(same(
        40,
        &[("1", "Market order"), ("2", "2"), ("4", "STOP_LIMIT")]
    ));
    assert!(!same(40, &[("1", "LIMIT"), ("2", "MARKET")]));
    assert!(!same(40, &[("3", "STOP_LIMIT")]));
    assert!(!same(40, &[("2", "OPENING_CALL")]));
    assert!(same(39, &[("1", "PARTIALLY_FILLED"), ("8", "REJECTED")]));
    assert!(!same(39, &[("8", "FILLED")]));
    assert!(!same(59, &[("0", "IMMEDIATE_OR_CANCEL")]));
    assert!(!same(54, &[("1", "SELL"), ("2", "BUY")]));
    assert!(!same(150, &[("4", "NEW")]));
    // A shared word is not enough.
    assert!(!same(59, &[("1", "GOOD_TIL_DATE")]));
    assert!(!same(59, &[("6", "GOOD_TIL_CANCEL")]));
    assert!(same(
        59,
        &[("1", "GOOD_TIL_CANCEL"), ("6", "Good until date")]
    ));
    assert!(!same(40, &[("3", "Stop limit order")]));
    assert!(!same(40, &[("4", "Stop order")]));
    assert!(!same(54, &[("2", "SHORT_SELL")]));
    assert!(same(377, &[("Y", "YES"), ("N", "NO")]));
    assert!(!same(377, &[("Y", "NO"), ("N", "YES")]));
    for version in Version::ALL {
        for number in order_fields(version) {
            let field = version.dictionary().field(number).unwrap();
            assert!(same_values(field, field), "{number}");
            // No description can stand for two codes.
            let meanings: BTreeSet<_> = field.values.iter().map(|v| meaning(v.name)).collect();
            assert_eq!(meanings.len(), field.values.len(), "{version:?} {number}");
            assert!(!meanings.contains(&Vec::new()), "{version:?} {number}");
        }
    }
}

/// Each tag that the app puts in an order message, or in a reply to one, is a tag that must keep
/// its meaning.
#[test]
fn the_gate_covers_every_tag_of_the_order_messages() {
    use crate::model::execution::Action;
    use crate::model::multileg::{MultilegAssetClass, MultilegTicket};
    use crate::model::templates::COMMON_ORDER_TAG_SPECS;
    use crate::model::{Order, OrderKind, OrderValues};
    for version in Version::ALL {
        let gate = order_fields(version);
        let check = |message: crate::model::Application| {
            assert!(
                ORDER_MESSAGES.iter().any(|(kind, _)| *kind == message.kind),
                "35={}",
                message.kind
            );
            for (number, _) in &message.fields {
                assert!(
                    gate.contains(number),
                    "{version:?} 35={} {number}",
                    message.kind
                );
            }
        };
        let values = OrderValues {
            symbol: "ABC".into(),
            side: "1".into(),
            order_type: "4".into(),
            quantity: "100".into(),
            price: "10".into(),
            stop_price: "9".into(),
            time_in_force: "6".into(),
            expire_date: "20270101".into(),
            customer: "DESK".into(),
            ..OrderValues::default()
        };
        for kind in [OrderKind::New, OrderKind::Replace, OrderKind::Cancel] {
            let order = Order::new(kind, values.clone(), "OLD-1".into());
            check(
                order
                    .application(version, "NEW-1".into(), UtcMillis(1))
                    .unwrap(),
            );
        }
        for spec in COMMON_ORDER_TAG_SPECS
            .iter()
            .filter(|spec| spec.supported_in(version))
        {
            assert!(gate.contains(&spec.tag), "{version:?} {}", spec.tag);
        }
        for action in [
            Action::Acknowledge,
            Action::Status,
            Action::RejectCancel,
            Action::RejectReplace,
        ] {
            let kind = action.msg_type();
            assert!(ORDER_MESSAGES.iter().any(|(known, _)| *known == kind));
        }
        if version != Version::Fix42 {
            for class in [MultilegAssetClass::Options, MultilegAssetClass::Futures] {
                let ticket = MultilegTicket::default_for(class);
                check(
                    ticket
                        .application_with_additional(version, "M-1".into(), UtcMillis(1), "")
                        .unwrap(),
                );
            }
        }
    }
}

/// A dictionary can keep the order fields and use tag 95 as text. The OMS suite and the load tests
/// then run, so they must read its messages.
#[test]
fn the_suite_reads_messages_with_the_length_fields_of_the_dictionary() {
    let raw = row("8", "55=2330|38=1000|95=T01|96=Taipei").raw;
    let message = Msg::parse(venue().dialect(), &raw).unwrap();
    assert_eq!(message.get(96), Some("Taipei"));
    assert_eq!(Msg::parse(Version::Fix44, &raw), None);
}

/// The header fields of the venue go to the front, and the preview shows the order on the wire.
/// The session cannot write a group in the header.
#[test]
fn header_fields_move_to_the_front_and_header_groups_are_refused() {
    let options = RawFixOptions::default();
    let input = "35=D|11=B7|54=2|55=2330|50=P9|38=1000";
    let preview = analyze(input, &options).wire_preview;
    let at = |field: &str| {
        preview
            .find(field)
            .unwrap_or_else(|| panic!("{field}: {preview}"))
    };
    assert!(at("50=P9") < at("11=B7"));

    let hops = VENUE
        .replace(
            "  </header>",
            "    <group name=\"NoHops\" required=\"N\">\n      \
             <field name=\"HopCompID\" required=\"N\"/>\n    </group>\n  </header>",
        )
        .replace(
            "  </fields>",
            "    <field number=\"627\" name=\"NoHops\" type=\"NUMINGROUP\"/>\n    \
             <field number=\"628\" name=\"HopCompID\" type=\"STRING\"/>\n  </fields>",
        );
    // The body of 35=U1 has the same group, which does not make it free in other messages.
    let answer = "msgtype=\"U1\" msgcat=\"app\">\n";
    assert!(hops.contains(answer));
    let in_answer = hops.replace(
        answer,
        &format!(
            "{answer}      <group name=\"NoHops\" required=\"N\">\n        \
             <field name=\"HopCompID\" required=\"N\"/>\n      </group>\n"
        ),
    );
    let load = |xml: &str| {
        SessionDictionary::load(Version::Fix44, "hops.xml", xml)
            .unwrap()
            .dialect()
    };
    let sends = |dialect: Dialect, input: &str| {
        let built = build_raw_application(dialect, "A", "B", input, &options, UtcMillis(1));
        let refused = analyze_raw_fix(dialect, "A", "B", input, &options)
            .issues
            .iter()
            .any(|issue| issue.message.contains("header group"));
        assert!(!(built.is_ok() && refused), "{input}");
        !refused
    };
    let unknown = input.replace("35=D", "35=ZZ");
    for group in ["627=1", "628=HOP", "627=1|628=HOP"] {
        for dialect in [load(&hops), load(&in_answer)] {
            for start in [input, unknown.as_str()] {
                assert!(!sends(dialect, &format!("{start}|{group}")), "{group}");
            }
        }
    }
    let answer = "35=U1|11=B7|627=1|628=HOP";
    assert!(sends(load(&in_answer), answer));
    assert!(!sends(load(&hops), answer));
    let fields = vec![(627, "1".to_owned()), (628, "HOP".to_owned())];
    assert!(Application::new(load(&in_answer), "U1", fields.clone()).is_ok());
    assert!(Application::new(load(&in_answer), "ZZ", fields).is_err());
}
