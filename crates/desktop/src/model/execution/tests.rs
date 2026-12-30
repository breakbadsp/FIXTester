#![allow(clippy::unwrap_used)]

use fix_codec::{Decoder, Encoder};
use proptest::prelude::*;

use super::automation::{Automation, Response, Rule, Settings};
use super::*;
use crate::store::{Direction, Entry};

fn test_frame(version: Version, kind: &str, body: &[(u32, &str)]) -> Vec<u8> {
    let mut encoder = Encoder::new(1024);
    let mut message = encoder.start(kind.as_bytes());
    message.field(34, b"1");
    for (tag, value) in body {
        message.field(*tag, value.as_bytes());
    }
    message
        .finish(version.begin_string().as_bytes())
        .unwrap()
        .to_vec()
}

fn received(version: Version, kind: &str, body: &[(u32, &str)]) -> Context {
    let raw = test_frame(version, kind, body);
    Context::read(
        version,
        &Entry {
            id: 7,
            time: UtcMillis(0),
            direction: Direction::Received,
            kind: kind.into(),
            seq: "1".into(),
            summary: String::new(),
            status: "Received".into(),
            transferred: raw.len(),
            raw,
        },
    )
    .unwrap()
}

proptest! {
    #[test]
    fn automated_order_chains_preserve_quantities_and_reject_stale_references(
        version in prop::sample::select(vec![Version::Fix42, Version::Fix43, Version::Fix44]),
        initial in 2u64..50,
        replacements in prop::collection::vec(1u64..30, 1..12),
    ) {
        let partial = Rule {
            response: Response::PartialFill,
            quantity: "1".into(),
            ..Rule::default()
        };
        let rules = Settings {
            enabled: true,
            rules: [partial.clone(), partial, Rule {
                response: Response::FullFill,
                ..Rule::default()
            }],
        }.compile().unwrap().unwrap();
        let mut automation = Automation::new(&rules);
        let mut decoder = Decoder::new(64);
        let mut current = "NEW".to_owned();
        let mut quantity = initial;
        let mut filled = 1;
        let raw = test_frame(version, "D", &[
            (11, &current), (55, "XYZ"), (54, "1"), (38, &initial.to_string()),
            (40, "2"), (44, "12"),
        ]);
        let message = decoder.decode(&raw).unwrap();
        let plan = automation.plan(version, &message, || Ok("ORDER".into())).unwrap().unwrap();
        prop_assert_eq!(plan.reports.len(), 2);
        prop_assert_eq!(plan.reports[1].value(14), "1");
        prop_assert_eq!(plan.reports[1].value(151), (initial - 1).to_string());
        automation.apply(plan);

        for (index, amount) in replacements.into_iter().enumerate() {
            let next = format!("REPLACE-{index}");
            let requested = if amount <= filled { amount } else { filled + amount + 2 };
            let raw = test_frame(version, "G", &[
                (11, &next), (41, &current), (37, "ORDER"), (55, "XYZ"), (54, "1"),
                (38, &requested.to_string()), (40, "2"), (44, "12"),
            ]);
            let message = decoder.decode(&raw).unwrap();
            let plan = automation.plan(version, &message, || Ok("unused".into())).unwrap().unwrap();
            let closed = requested <= filled;
            quantity = requested.max(filled);
            prop_assert_eq!(plan.reports.len(), if closed { 1 } else { 2 });
            if !closed {
                filled += 1;
            }
            let report = plan.reports.last().unwrap();
            prop_assert_eq!(report.value(38), quantity.to_string());
            prop_assert_eq!(report.value(14), filled.to_string());
            prop_assert_eq!(report.value(151), (quantity - filled).to_string());
            automation.apply(plan);
            let stale = test_frame(version, "F", &[
                (11, &format!("STALE-{index}")), (41, &current), (54, "1"), (55, "XYZ"),
            ]);
            let message = decoder.decode(&stale).unwrap();
            prop_assert!(automation.plan(version, &message, || Ok("unused".into())).is_err());
            current = next;
            if closed {
                break;
            }
        }

        let raw = test_frame(version, "F", &[(11, "CANCEL"), (41, &current), (54, "1"), (55, "XYZ")]);
        let message = decoder.decode(&raw).unwrap();
        let plan = automation.plan(version, &message, || Ok("unused".into()));
        if quantity == filled {
            prop_assert!(plan.is_err());
        } else {
            let plan = plan.unwrap().unwrap();
            prop_assert_eq!(plan.reports.len(), 2);
            let trade = &plan.reports[0];
            prop_assert_eq!(trade.value(32), (quantity - filled).to_string());
            prop_assert_eq!(trade.value(14), quantity.to_string());
            prop_assert_eq!(trade.value(151), "0");
        }
    }
}

fn fill_inputs(report: &mut Report) {
    let full_fill = report.action == Action::FullFill;
    let order_qty = report.value(38).to_owned();
    for field in report.fields_mut() {
        if field.required && field.value.is_empty() {
            field.value = match field.tag {
                6 | 31 => "10.25",
                14 if full_fill => &order_qty,
                14 | 32 => "2",
                151 => "3",
                19 => "TRADE-1",
                39 => "1",
                378 => "0",
                _ => "",
            }
            .into();
        }
    }
}

#[test]
fn all_execution_actions_use_standard_version_codes() {
    use Action::{
        Acknowledge, Bust, Calculated, Cancel, Correct, DoneForDay, Expire, FullFill, PartialFill,
        PendingCancel, PendingNew, PendingReplace, Reject, Replace, Restate, Status, Stopped,
        Suspended,
    };
    // Each row gives action, source, 4.2 transaction, 4.2 and later execution types, and order status.
    let cases = [
        (PendingNew, "D", "0", "A", "A", "A"),
        (Acknowledge, "D", "0", "0", "0", "0"),
        (Reject, "D", "0", "8", "8", "8"),
        (PartialFill, "D", "0", "1", "F", "1"),
        (FullFill, "D", "0", "2", "F", "2"),
        (PendingCancel, "F", "0", "6", "6", "6"),
        (Cancel, "F", "0", "4", "4", "4"),
        (PendingReplace, "G", "0", "E", "E", "E"),
        (Replace, "G", "0", "5", "5", "5"),
        (Expire, "D", "0", "C", "C", "C"),
        (DoneForDay, "D", "0", "3", "3", "3"),
        (Stopped, "D", "0", "7", "7", "7"),
        (Suspended, "D", "0", "9", "9", "9"),
        (Calculated, "D", "0", "B", "B", "B"),
        (Restate, "D", "0", "D", "D", "1"),
        (Status, "H", "3", "1", "I", "1"),
        (Correct, "D", "2", "1", "G", "1"),
        (Bust, "D", "1", "1", "H", "1"),
    ];
    for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
        for (action, source, trans, legacy, modern, status) in cases {
            let context = received(
                version,
                source,
                &[
                    (11, "CURRENT"),
                    (37, "ORDER-1"),
                    (41, "ORIGINAL"),
                    (54, "1"),
                    (55, "XYZ"),
                    (38, "5"),
                ],
            );
            let mut report = Report::draft(&context, None, action).unwrap();
            for field in report.fields_mut() {
                if field.tag == 38 && field.value.is_empty() {
                    "5".clone_into(&mut field.value);
                }
            }
            fill_inputs(&mut report);
            let (exec_type, transaction) = if version == Version::Fix42 {
                (legacy, Some(trans))
            } else {
                (modern, None)
            };
            let status = if action == Replace && version == Version::Fix44 {
                "1"
            } else {
                status
            };
            assert_report(&report, version, exec_type, transaction, status);
        }
    }
}

fn assert_report(
    report: &Report,
    version: Version,
    exec_type: &str,
    transaction: Option<&str>,
    status: &str,
) {
    use Action::{Bust, Correct, FullFill, PartialFill, Restate, Status};
    let action = report.action;
    let exec_id = if action == Status { "0" } else { "EXEC-2" };
    let app = report.application(UtcMillis(0), exec_id.into()).unwrap();
    assert_eq!(app.kind, "8");
    let legacy_version = version == Version::Fix42;
    let value = |tag| {
        app.fields
            .iter()
            .find(|(num, _)| *num == tag)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(value(39), Some(status), "{version:?} {action:?}");
    assert_eq!(value(150), Some(exec_type));
    assert_eq!(value(20), transaction);
    assert_eq!(
        value(19),
        matches!(action, Correct | Bust).then_some("TRADE-1")
    );
    assert_eq!(value(378), (action == Restate).then_some("0"));
    assert_eq!(value(17), Some(exec_id));
    if matches!(action, PartialFill | FullFill | Correct) {
        assert_eq!(value(31), Some("10.25"));
        assert_eq!(value(32), Some("2"));
    } else if legacy_version && action != Status {
        assert_eq!(value(31), Some("0"));
        assert_eq!(value(32), Some("0"));
    } else {
        assert_eq!(value(31), None);
        assert_eq!(value(32), None);
    }
    let dict = version.dictionary();
    for tag in dict.message("8").unwrap().body.required {
        assert!(value(*tag).is_some(), "{version:?} {action:?} tag {tag}");
    }
    for (tag, data) in &app.fields {
        assert!(
            dict.is_valid_value(*tag, data),
            "{version:?} {action:?} tag {tag}"
        );
    }
}

#[test]
fn request_rejections_keep_chain_and_reject_the_request() {
    for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
        for (kind, action, code) in [
            ("F", Action::RejectCancel, "1"),
            ("G", Action::RejectReplace, "2"),
            ("AC", Action::RejectReplace, "2"),
        ] {
            if version == Version::Fix42 && kind == "AC" {
                continue;
            }
            let context = received(
                version,
                kind,
                &[
                    (11, "REQUEST"),
                    (41, "WORKING"),
                    (37, "OID-3"),
                    (66, "LIST-7"),
                ],
            );
            // Negative/out-of-sequence QA tests can also draft Reject against a cancel/replace request.
            assert!(Report::draft(&context, None, Action::Reject).is_ok());
            let mut report = Report::draft(&context, None, action).unwrap();
            assert!(report.validate().is_err());
            fill_inputs(&mut report);
            let app = report.application(UtcMillis(0), String::new()).unwrap();
            assert_eq!(app.kind, "9");
            let find = |tag| {
                app.fields
                    .iter()
                    .find(|(num, _)| *num == tag)
                    .map(|(_, value)| value.as_str())
            };
            for (tag, value) in [
                (11, "REQUEST"),
                (37, "OID-3"),
                (41, "WORKING"),
                (39, "1"),
                (434, code),
            ] {
                assert_eq!(find(tag), Some(value));
            }
            assert_eq!(
                find(66),
                version
                    .dictionary()
                    .message("9")
                    .unwrap()
                    .body
                    .contains(66)
                    .then_some("LIST-7")
            );
            for tag in [17, 20, 150] {
                assert_eq!(find(tag), None);
            }
        }
    }
}

#[test]
fn fills_and_status_require_explicit_context_when_the_order_has_no_state() {
    let context = received(
        Version::Fix44,
        "D",
        &[
            (11, "REQUEST"),
            (55, "XYZ"),
            (54, "1"),
            (38, "5"),
            (44, "10"),
        ],
    );
    for action in [
        Action::PartialFill,
        Action::FullFill,
        Action::Status,
        Action::Correct,
        Action::Bust,
    ] {
        let mut report = Report::draft(&context, None, action).unwrap();
        assert!(report.validate().is_err());
        for field in report.fields_mut() {
            if matches!(field.tag, 14 | 6 | 31 | 32 | 19) {
                assert_eq!(field.value, "");
            }
        }
    }
    let status = received(
        Version::Fix44,
        "H",
        &[(11, "REQUEST"), (55, "XYZ"), (54, "1")],
    );
    let report = Report::draft(&status, None, Action::Status).unwrap();
    assert_eq!(report.value(37), "");
    // Any execution action can be drafted even from a Status request for negative QA testing.
    assert!(Report::draft(&status, None, Action::Cancel).is_ok());
}

fn set_field(report: &mut Report, tag: u32, value: &str) {
    value.clone_into(
        &mut report
            .fields_mut()
            .iter_mut()
            .find(|field| field.tag == tag)
            .unwrap()
            .value,
    );
}

#[test]
fn full_fill_checks_decimal_totals_exactly() {
    let context = received(
        Version::Fix44,
        "D",
        &[
            (11, "FULL"),
            (54, "1"),
            (55, "XYZ"),
            (38, "9007199254740993.000"),
        ],
    );
    let mut report = Report::draft(&context, None, Action::FullFill).unwrap();
    fill_inputs(&mut report);
    set_field(&mut report, 14, "9007199254740992.999999999");
    assert!(report.validate().is_err());
    set_field(&mut report, 14, "09007199254740993.0");
    assert!(report.validate().is_ok());
    set_field(&mut report, 151, "0.000000001");
    assert!(report.validate().is_err());
}

#[test]
fn gtd_requires_a_valid_expiry_and_accepts_either_supported_field() {
    for version in Version::ALL {
        let context = received(
            version,
            "D",
            &[
                (11, "GTD"),
                (54, "1"),
                (55, "XYZ"),
                (38, "5"),
                (59, "6"),
                (432, "20271231"),
            ],
        );
        let mut report = Report::draft(&context, None, Action::Acknowledge).unwrap();
        assert_eq!(report.value(432), "20271231");
        assert!(report.validate().is_ok());
        set_field(&mut report, 432, "");
        assert!(report.validate().is_err());
        set_field(&mut report, 126, "20271231-15:00:00");
        let app = report.application(UtcMillis(0), "EX-1".into()).unwrap();
        assert!(app.fields.contains(&(126, "20271231-15:00:00".into())));
        set_field(&mut report, 126, "20270229-15:00:00");
        assert!(report.validate().is_err());
    }
}

#[test]
fn cancel_reject_can_take_a_manual_list_id() {
    let context = received(
        Version::Fix44,
        "F",
        &[(11, "CANCEL"), (41, "CHILD"), (37, "VENUE")],
    );
    let mut report = Report::draft(&context, None, Action::RejectCancel).unwrap();
    fill_inputs(&mut report);
    set_field(&mut report, 66, "LIST-MANUAL");
    let app = report.application(UtcMillis(0), String::new()).unwrap();
    assert!(app.fields.contains(&(66, "LIST-MANUAL".into())));
}

fn entry(
    id: i64,
    direction: Direction,
    version: Version,
    kind: &str,
    body: &[(u32, &str)],
) -> Entry {
    let raw = test_frame(version, kind, body);
    Entry {
        id,
        time: UtcMillis(0),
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

fn aapl_exec(id: i64, exec_id: &str, extra: &[(u32, &str)]) -> Entry {
    let mut fields = vec![
        (37, "BROKER-99"),
        (17, exec_id),
        (11, "ORD-1"),
        (55, "AAPL"),
        (54, "1"),
        (38, "100"),
    ];
    fields.extend_from_slice(extra);
    entry(id, Direction::Sent, Version::Fix44, "8", &fields)
}

fn sample_aapl_chain() -> (Entry, Entry, Entry, Entry) {
    let d = entry(
        1,
        Direction::Received,
        Version::Fix44,
        "D",
        &[
            (11, "ORD-1"),
            (55, "AAPL"),
            (54, "1"),
            (38, "100"),
            (40, "2"),
            (44, "150.00"),
        ],
    );
    let ack = aapl_exec(
        2,
        "EX-1",
        &[(150, "0"), (39, "0"), (14, "0"), (151, "100"), (6, "0")],
    );
    let fill1 = aapl_exec(
        3,
        "EX-2",
        &[
            (150, "F"),
            (39, "1"),
            (32, "25"),
            (31, "149.80"),
            (14, "25"),
            (151, "75"),
            (6, "149.8"),
        ],
    );
    let fill2 = aapl_exec(
        4,
        "EX-3",
        &[
            (150, "F"),
            (39, "1"),
            (32, "25"),
            (31, "150.00"),
            (14, "50"),
            (151, "50"),
            (6, "149.9"),
        ],
    );
    (d, ack, fill1, fill2)
}

#[test]
fn populated_partial_fills_calculate_weighted_avg_and_reuse_order_id() {
    let (d, ack, fill1, _) = sample_aapl_chain();
    let ctx = Context::read(Version::Fix44, &d).unwrap();
    let mut defaults = ExecutionDefaults::default();

    let pop1 = Report::draft_populated(
        &ctx,
        None,
        Action::PartialFill,
        &[ack.clone(), d.clone()],
        &defaults,
    )
    .unwrap();
    assert_eq!(pop1.report.value(37), "BROKER-99");
    assert_eq!(pop1.report.value(32), "50");
    assert_eq!(pop1.report.value(31), "150.00");
    assert_eq!(pop1.report.value(14), "50");
    assert_eq!(pop1.report.value(151), "50");
    assert_eq!(pop1.report.value(6), "150");
    assert!(pop1.report.validate().is_ok());

    let mut r1 = pop1.report;
    let edited = std::collections::BTreeSet::from([32, 31]);
    set_field(&mut r1, 32, "25");
    set_field(&mut r1, 31, "149.80");
    r1.recalculate(&pop1.calc_base, &edited);
    assert_eq!(
        (r1.value(14), r1.value(151), r1.value(6)),
        ("25", "75", "149.8")
    );
    defaults.record_sent(&r1, "30=XNAS", "AAPL");

    let pop2 =
        Report::draft_populated(&ctx, None, Action::PartialFill, &[fill1, ack, d], &defaults)
            .unwrap();
    assert_eq!(pop2.report.value(37), "BROKER-99");
    assert_eq!(
        (pop2.report.value(32), pop2.report.value(31)),
        ("25", "150.00")
    );
    assert_eq!(
        (
            pop2.report.value(14),
            pop2.report.value(151),
            pop2.report.value(6),
        ),
        ("50", "50", "149.9")
    );
    assert_eq!(pop2.additional, "30=XNAS");
    assert!(pop2.report.validate().is_ok());
}

#[test]
fn populated_full_fill_and_bust_compute_exact_weighted_totals() {
    let (d, ack, fill1, fill2) = sample_aapl_chain();
    let history = [fill2.clone(), fill1, ack, d.clone()];
    let defaults = ExecutionDefaults::default();

    let ctx = Context::read(Version::Fix44, &d).unwrap();
    let pop_full =
        Report::draft_populated(&ctx, None, Action::FullFill, &history, &defaults).unwrap();
    assert_eq!(pop_full.report.value(37), "BROKER-99");
    assert_eq!(
        (
            pop_full.report.value(32),
            pop_full.report.value(14),
            pop_full.report.value(151),
            pop_full.report.value(6),
        ),
        ("50", "100", "0", "149.95")
    );
    assert!(pop_full.report.validate().is_ok());

    let bust_ctx = Context::read(Version::Fix44, &fill2).unwrap();
    let pop_bust =
        Report::draft_populated(&bust_ctx, None, Action::Bust, &history, &defaults).unwrap();
    assert_eq!(pop_bust.report.value(19), "EX-3");
    assert_eq!(
        (
            pop_bust.report.value(39),
            pop_bust.report.value(14),
            pop_bust.report.value(151),
            pop_bust.report.value(6),
        ),
        ("1", "25", "75", "149.8")
    );
    assert!(pop_bust.report.validate().is_ok());
}

/// No execution report lowers the CumQty (14) of an order: an Ack, Pending New, or Reject
/// after fills carries the order's CumQty, LeavesQty, and AvgPx.
#[test]
fn initial_reports_after_fills_never_lower_cum_qty() {
    let (d, ack, fill1, fill2) = sample_aapl_chain();
    let ctx = Context::read(Version::Fix44, &d).unwrap();
    let defaults = ExecutionDefaults::default();
    let totals = |action, history: &[Entry]| {
        let report = Report::draft_populated(&ctx, None, action, history, &defaults)
            .unwrap()
            .report;
        assert!(report.validate().is_ok(), "{action:?}");
        [14, 151, 6].map(|tag| report.value(tag).to_owned())
    };
    let filled = [fill2, fill1, ack.clone(), d.clone()];
    for action in [Action::Acknowledge, Action::PendingNew] {
        assert_eq!(totals(action, std::slice::from_ref(&d)), ["0", "100", "0"]);
        assert_eq!(totals(action, &filled), ["50", "50", "149.9"]);
    }
    assert_eq!(
        totals(Action::Reject, std::slice::from_ref(&d)),
        ["0", "0", "0"]
    );
    assert_eq!(totals(Action::Reject, &filled), ["50", "0", "149.9"]);
}

fn sample_msft_chain() -> (Entry, Entry, Entry, Entry) {
    let v = Version::Fix44;
    let d = entry(
        1,
        Direction::Received,
        v,
        "D",
        &[
            (11, "MKT-1"),
            (55, "MSFT"),
            (54, "2"),
            (38, "20"),
            (40, "1"),
            (1, "ACCT-7"),
        ],
    );
    let fill = entry(
        2,
        Direction::Sent,
        v,
        "8",
        &[
            (37, "OID-7"),
            (17, "EX-7"),
            (11, "MKT-1"),
            (150, "F"),
            (39, "1"),
            (55, "MSFT"),
            (54, "2"),
            (38, "20"),
            (32, "8"),
            (31, "410.50"),
            (14, "8"),
            (151, "12"),
            (6, "410.5"),
        ],
    );
    let cancel_req = entry(
        3,
        Direction::Received,
        v,
        "F",
        &[(11, "CXL-1"), (41, "MKT-1"), (55, "MSFT"), (54, "2")],
    );
    let replace_req = entry(
        4,
        Direction::Received,
        v,
        "G",
        &[
            (11, "RPL-1"),
            (41, "MKT-1"),
            (55, "MSFT"),
            (54, "2"),
            (38, "30"),
            (40, "2"),
            (44, "412.00"),
        ],
    );
    (d, fill, cancel_req, replace_req)
}

#[test]
fn populated_cancel_replace_and_restate_inherit_existing_order_state() {
    let (d, fill, cancel_req, replace_req) = sample_msft_chain();
    let history = [replace_req.clone(), cancel_req.clone(), fill, d.clone()];
    let defaults = ExecutionDefaults::default();

    let cxl_ctx = Context::read(Version::Fix44, &cancel_req).unwrap();
    let cxl = Report::draft_populated(&cxl_ctx, None, Action::Cancel, &history, &defaults).unwrap();
    assert_eq!(
        (
            cxl.report.value(37),
            cxl.report.value(38),
            cxl.report.value(1),
            cxl.report.value(14),
            cxl.report.value(151),
            cxl.report.value(6),
        ),
        ("OID-7", "20", "ACCT-7", "8", "0", "410.5")
    );
    assert!(cxl.report.validate().is_ok());

    let rej_cxl =
        Report::draft_populated(&cxl_ctx, None, Action::RejectCancel, &history, &defaults).unwrap();
    assert_eq!(
        (rej_cxl.report.value(37), rej_cxl.report.value(39)),
        ("OID-7", "1")
    );
    assert!(rej_cxl.report.validate().is_ok());

    let rpl_ctx = Context::read(Version::Fix44, &replace_req).unwrap();
    let pend = Report::draft_populated(&rpl_ctx, None, Action::PendingReplace, &history, &defaults)
        .unwrap();
    assert_eq!(
        (
            pend.report.value(37),
            pend.report.value(38),
            pend.report.value(14),
            pend.report.value(151),
        ),
        ("OID-7", "20", "8", "12")
    );
    assert!(pend.report.validate().is_ok());

    let rpl =
        Report::draft_populated(&rpl_ctx, None, Action::Replace, &history, &defaults).unwrap();
    assert_eq!(
        (
            rpl.report.value(37),
            rpl.report.value(39),
            rpl.report.value(38),
            rpl.report.value(14),
            rpl.report.value(151),
        ),
        ("OID-7", "1", "30", "8", "22")
    );
    assert!(rpl.report.validate().is_ok());

    let d_ctx = Context::read(Version::Fix44, &d).unwrap();
    let restate =
        Report::draft_populated(&d_ctx, None, Action::Restate, &history, &defaults).unwrap();
    assert_eq!(
        (
            restate.report.value(39),
            restate.report.value(378),
            restate.report.value(14),
            restate.report.value(151),
        ),
        ("1", "4", "8", "12")
    );
    assert!(restate.report.validate().is_ok());
}

#[test]
fn market_order_full_fill_uses_persisted_symbol_price() {
    let mkt = entry(
        10,
        Direction::Received,
        Version::Fix44,
        "D",
        &[
            (11, "MKT-2"),
            (55, "MSFT"),
            (54, "1"),
            (38, "10"),
            (40, "1"),
        ],
    );
    let mut defaults = ExecutionDefaults::default();
    defaults
        .symbol_prices
        .insert("MSFT".into(), "411.00".into());

    let ctx = Context::read(Version::Fix44, &mkt).unwrap();
    let fill = Report::draft_populated(&ctx, None, Action::FullFill, &[mkt], &defaults).unwrap();
    assert_eq!(
        (
            fill.report.value(31),
            fill.report.value(32),
            fill.report.value(14),
            fill.report.value(151),
            fill.report.value(6),
        ),
        ("411.00", "10", "10", "0", "411")
    );
    assert!(fill.report.validate().is_ok());
}

#[test]
fn recalculate_respects_manually_edited_fields_and_persisted_partial_clamps_to_remaining() {
    let version = Version::Fix44;
    let d = entry(
        1,
        Direction::Received,
        version,
        "D",
        &[
            (11, "SMALL"),
            (55, "SPREAD"),
            (54, "1"),
            (38, "5"),
            (40, "2"),
            (44, "-0.25"),
        ],
    );
    let ctx = Context::read(version, &d).unwrap();
    let mut defaults = ExecutionDefaults::default();
    defaults.actions.insert(
        Action::PartialFill.key().into(),
        ExecutionActionDefaults {
            last_qty: "10".into(),
            ..ExecutionActionDefaults::default()
        },
    );
    // Persisted qty 10 >= remaining 5, so it falls back to clean half (2) instead of invalid 10.
    let mut pop =
        Report::draft_populated(&ctx, None, Action::PartialFill, &[d], &defaults).unwrap();
    assert_eq!(pop.report.value(32), "2");
    assert_eq!(pop.report.value(14), "2");
    assert_eq!(pop.report.value(151), "3");
    assert_eq!(pop.report.value(6), "-0.25");
    assert!(pop.report.validate().is_ok());

    // Manually editing CumQty prevents LastQty changes from clobbering CumQty.
    let mut edited = std::collections::BTreeSet::new();
    set_field(&mut pop.report, 14, "4");
    edited.insert(14);
    set_field(&mut pop.report, 32, "3");
    edited.insert(32);
    pop.report.recalculate(&pop.calc_base, &edited);
    assert_eq!(pop.report.value(14), "4");
    assert_eq!(pop.report.value(151), "2");

    // record_edits returns false when nothing edited, true when a preference tag changed.
    let empty = std::collections::BTreeSet::new();
    assert!(!defaults.record_edits(&pop.report, "", "SPREAD", &empty, false));
    assert!(defaults.record_edits(&pop.report, "9001=ok", "SPREAD", &edited, true));
    assert_eq!(defaults.for_action(Action::PartialFill).last_qty, "3");
    assert_eq!(
        defaults.for_action(Action::PartialFill).additional,
        "9001=ok"
    );
}

#[test]
fn every_offered_action_parses_from_its_key() {
    for source in [
        Source::New,
        Source::List,
        Source::Cancel,
        Source::Replace,
        Source::Status,
        Source::Trade,
    ] {
        for action in source.actions() {
            assert_eq!(Action::from_key(action.key()), Some(*action));
        }
    }
    assert_eq!(Action::from_key("nonsense"), None);
    assert_eq!(ALL_ACTIONS.len(), 20);
}

#[test]
fn negative_execution_supports_skip_validation_custom_17_150_and_raw_handoff() {
    let ctx = received(
        Version::Fix44,
        "D",
        &[
            (11, "ORD-NEG"),
            (55, "AAPL"),
            (54, "1"),
            (38, "100"),
            (40, "2"),
            (44, "150.00"),
        ],
    );
    // Out-of-sequence: draft RejectReplace (35=9) directly on a NewOrderSingle (35=D).
    let rej_rpl = Report::draft(&ctx, None, Action::RejectReplace).unwrap();
    assert_eq!(rej_rpl.value(41), "ORD-NEG");
    assert_eq!(rej_rpl.value(434), "2");

    // Overfill + custom ExecID (17) + custom ExecType (150) + custom OrdStatus (39) with skip_validation.
    let mut fill = Report::draft(&ctx, None, Action::FullFill).unwrap();
    set_field(&mut fill, 32, "150");
    set_field(&mut fill, 31, "150.00");
    set_field(&mut fill, 14, "150");
    set_field(&mut fill, 151, "5");
    set_field(&mut fill, 6, "150.00");
    set_field(&mut fill, 17, "DUP-EX-1");
    set_field(&mut fill, 150, "0");
    set_field(&mut fill, 39, "Z");
    assert!(fill.validate().is_err());

    let raw_handoff = fill.to_raw_fix("9001=NEG");
    assert!(raw_handoff.contains("35=8"));
    assert!(raw_handoff.contains("17=DUP-EX-1"));
    assert!(raw_handoff.contains("150=0"));
    assert!(raw_handoff.contains("39=Z"));
    assert!(raw_handoff.contains("9001=NEG"));

    fill.skip_validation = true;
    assert!(fill.validate().is_ok());
    assert_eq!(fill.exec_id(), Some("DUP-EX-1"));
    let app = fill.application(UtcMillis(0), "UNUSED".into()).unwrap();
    let get = |tag| {
        app.fields
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get(17), Some("DUP-EX-1"));
    assert_eq!(get(150), Some("0"));
    assert_eq!(get(39), Some("Z"));
    assert_eq!(get(14), Some("150"));
    assert_eq!(get(151), Some("5"));
}

#[test]
fn rejected_replace_does_not_pollute_working_terms_in_later_drafts() {
    let raw_d = test_frame(
        Version::Fix44,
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
    let raw_g = test_frame(
        Version::Fix44,
        "G",
        &[
            (11, "C2"),
            (41, "C1"),
            (55, "AAPL"),
            (54, "1"),
            (38, "500"),
            (40, "2"),
            (44, "999.00"),
        ],
    );
    let raw_9 = test_frame(
        Version::Fix44,
        "9",
        &[(37, "O1"), (11, "C2"), (41, "C1"), (39, "0"), (434, "2")],
    );
    let mk = |id, direction, kind: &str, raw: Vec<u8>| Entry {
        id,
        time: UtcMillis(0),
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
    };
    let e_d = mk(1, Direction::Received, "D", raw_d);
    let e_g = mk(2, Direction::Received, "G", raw_g);
    let e_9 = mk(3, Direction::Sent, "9", raw_9);
    let ctx = Context::read(Version::Fix44, &e_d).unwrap();
    let pop = Report::draft_populated(
        &ctx,
        None,
        Action::FullFill,
        &[e_d, e_g, e_9],
        &ExecutionDefaults::default(),
    )
    .unwrap();
    assert_eq!(pop.report.value(38), "100");
    assert_eq!(pop.report.value(31), "150.00");
}
