//! FIXTester as a faulty client and a faulty venue, against OMSes that react right and wrong.
use super::tests::desk::{Slip, Style};
use super::tests::{Fault, Oms, VERSIONS, Wire, options, simulate_oms};
use super::*;

fn faulty() -> impl Iterator<Item = Scenario> {
    Scenario::ALL.into_iter().filter(|s| s.is_faulty())
}

/// The faulty groups, and the two older scenarios that also need a refusal.
fn judged() -> impl Iterator<Item = Scenario> {
    faulty().chain([Scenario::CancelTooLate, Scenario::ReplaceTooLate])
}

fn pairs() -> impl Iterator<Item = [Version; 2]> {
    VERSIONS
        .into_iter()
        .flat_map(|client| VERSIONS.map(|venue| [client, venue]))
}

fn run(
    [client, venue]: [Version; 2],
    scenario: Scenario,
    slip: Slip,
    style: Style,
) -> (Verdict, Vec<Wire>) {
    let mut oms = Oms::new(client, venue, Fault::None);
    (oms.desk.slip, oms.desk.style) = (slip, style);
    let options = options(client, venue);
    let (verdict, _, wire) = simulate_oms(&options, scenario, oms, || 0, |_, _, _| {});
    (verdict, wire)
}

/// The orders that the venue received and that its reports leave open.
fn open_orders(wire: &[Wire]) -> Vec<String> {
    // Each ClOrdID of an order, and the last LeavesQty.
    let mut orders: Vec<(Vec<String>, Option<String>)> = Vec::new();
    for (_, _, sent, msg) in wire.iter().filter(|(_, leg, ..)| *leg == Leg::Venue) {
        let id = msg.get(11).unwrap_or_default();
        if !sent && msg.kind == "D" {
            orders.push((vec![id.to_owned()], None));
        }
        let old = msg.get(41).unwrap_or(id);
        let order = orders
            .iter_mut()
            .find(|(names, _)| names.iter().any(|name| name == id || name == old));
        let cancels = *sent && msg.kind == "8" && msg.get(150) == Some("4");
        if cancels
            && order
                .as_ref()
                .is_none_or(|(_, l)| l.as_deref() == Some("0"))
        {
            orders.push((vec![format!("{id} canceled, but it was not open")], None));
            continue;
        }
        let Some((names, leaves)) = order.filter(|_| *sent && msg.kind == "8") else {
            continue;
        };
        if msg.get(150) == Some("8") && leaves.is_some() {
            orders.push((vec![format!("{id} rejected twice")], None));
            continue;
        }
        // An acknowledgement after a fill says nothing about the order now.
        let late = msg.get(150) == Some("0") && !matches!(msg.get(20), Some("1" | "2"));
        if !late || leaves.is_none() {
            *leaves = msg.get(151).map(str::to_owned);
        }
        names.push(id.to_owned());
    }
    orders.retain(|(_, leaves)| leaves.as_deref() != Some("0"));
    orders
        .into_iter()
        .map(|(names, _)| names.join("/"))
        .collect()
}

#[test]
fn a_correct_oms_passes_in_every_version_pair_and_in_every_lawful_way() {
    let mut wrong = Vec::new();
    for pair in pairs() {
        for scenario in judged() {
            for style in Style::ALL {
                let (v, sent) = run(pair, scenario, Slip::None, style);
                let open = open_orders(&sent);
                if !v.pass || !open.is_empty() {
                    wrong.push(format!(
                        "{pair:?} {scenario:?} {style:?}: {} {open:?}",
                        v.reason
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
}

use Scenario as S;

const ORDERS: &[S] = &[
    S::DuplicateIdOpen,
    S::DuplicateIdClosed,
    S::ZeroQuantity,
    S::MissingSide,
    S::UnknownOrdType,
    S::RestrictedInstrument,
    S::UnknownInstrument,
];
/// A venue can judge these orders as well.
const STEPS: &[S] = &[S::OffTickPrice, S::OffLotQuantity];
const REQUESTS: &[S] = &[
    S::CancelUnknownOrder,
    S::ReplaceUnknownOrder,
    S::CancelCanceledOrder,
    S::ReplaceCanceledOrder,
    S::CancelRejectedOrder,
    S::ReplaceRejectedOrder,
    S::CancelWhileReplacePending,
    S::ReplaceWhileCancelPending,
    S::ReplaceBelowCumQty,
    S::CancelTooLate,
    S::ReplaceTooLate,
];
const REPEATS: &[S] = &[S::RepeatedFill, S::RepeatedFillPossResend];
const CLOSED: &[S] = &[S::FillAfterCancel, S::FillAfterReject, S::FillAfterExpire];
const REFERENCES: &[S] = &[
    S::BustUnknownFill,
    S::CorrectUnknownFill,
    S::BustBustedFill,
    S::CorrectBustedFill,
];
const NEW: &str = "as a new";
/// The OMS already fails the correct steps, so the run is inconclusive.
const EARLY: &str = "did not get as far as the faulty message";

type Expected = &'static [(&'static [S], &'static str)];

/// Each slip, the scenarios that must find it with the words of the reason, and no other one.
/// FIX 4.2 can show a wrong total in the ExecType, so a `|` separates two forms of the words.
const SLIPS: &[(Slip, Expected)] = &[
    (
        Slip::TakesOrder,
        &[(ORDERS, "The OMS must refuse the order")],
    ),
    (
        Slip::RefusesAndTakesOrder,
        &[(ORDERS, "The OMS must refuse"), (STEPS, "Unexpected 35=8")],
    ),
    (
        Slip::IgnoresOrder,
        &[(ORDERS, "No answer to the order"), (STEPS, "No answer")],
    ),
    (
        Slip::AcksOrder,
        &[(ORDERS, "did not refuse"), (STEPS, "did not refuse")],
    ),
    (
        Slip::UsedExecId,
        &[(ORDERS, "ExecID (17)"), (STEPS, "ExecID (17)")],
    ),
    (
        Slip::RejectsWithLeaves,
        &[(ORDERS, "LeavesQty (151)"), (STEPS, "LeavesQty (151)")],
    ),
    (
        Slip::RepairsOrder,
        &[
            (ORDERS, "The OMS must refuse"),
            (
                &[S::OffTickPrice],
                "Price (44) is \"10.25\", expected 10.255",
            ),
            (
                &[S::OffLotQuantity],
                "OrderQty (38) is \"100\", expected 100.5",
            ),
        ],
    ),
    (
        Slip::TakesCopy,
        &[(&[S::ResentKnownOrder], "a second time")],
    ),
    (
        Slip::IgnoresResentNew,
        &[(&[S::ResentNewOrder], "No NewOrderSingle on the venue leg")],
    ),
    (
        Slip::IgnoresRequest,
        &[(REQUESTS, "No answer to the Order")],
    ),
    (Slip::RefusesAndTakesRequest, &[(REQUESTS, "")]),
    (
        Slip::RejectsOrderForRequest,
        &[(REQUESTS, "An OrderCancelReject (35=9) is the answer")],
    ),
    (Slip::WrongRequestStatus, &[(REQUESTS, "OrdStatus (39)")]),
    (Slip::WrongRequestId, &[(REQUESTS, "OrigClOrdID (41)")]),
    (
        Slip::WrongResponseTo,
        &[(REQUESTS, "CxlRejResponseTo (434)")],
    ),
    (
        Slip::KeepsRefusedTerms,
        &[(&[S::ReplaceBelowCumQty], "LeavesQty (151)|14=70 151=0")],
    ),
    (Slip::RelaysRepeat, &[(REPEATS, NEW)]),
    (Slip::CountsRepeat, &[(REPEATS, "CumQty (14)")]),
    (Slip::CapsOverfill, &[(&[S::Overfill], "CumQty (14)")]),
    (Slip::NegativeLeaves, &[(&[S::Overfill], "LeavesQty (151)")]),
    (
        Slip::LosesUndo,
        &[
            (&[S::Overfill, S::WrongTotals], "not the bust"),
            (&[S::BustBustedFill, S::CorrectBustedFill], EARLY),
        ],
    ),
    (Slip::ReopensClosed, &[(CLOSED, "OrdStatus (39)")]),
    (Slip::LateFillTotals, &[(CLOSED, "CumQty (14)")]),
    (
        Slip::RelaysLateAck,
        &[(&[S::LateAck, S::LateAckFilled], "After the late ack")],
    ),
    (
        Slip::CountsLateAck,
        &[(&[S::LateAck], "CumQty (14)|14=60 151=40")],
    ),
    (Slip::RelaysUnknownOrder, &[(&[S::UnknownOrderFill], NEW)]),
    (
        Slip::CountsUnknownOrder,
        &[(&[S::UnknownOrderFill], "CumQty (14)")],
    ),
    (Slip::MixedTotals, &[(&[S::WrongTotals], "CumQty (14)")]),
    (Slip::RelaysReference, &[(REFERENCES, NEW)]),
    (
        Slip::CountsReference,
        &[(REFERENCES, "CumQty (14)|14=90 151=10")],
    ),
    (
        Slip::RelaysCancelReject,
        &[(&[S::UnknownCancelReject], "did not send")],
    ),
    (
        Slip::LosesCancelReject,
        &[(REQUESTS, "No answer to the Order")],
    ),
    (
        Slip::RelaysTradeTwice,
        &[(&[S::Overfill, S::WrongTotals], NEW), (CLOSED, NEW)],
    ),
    (
        Slip::RelaysParkedBust,
        &[(
            &[S::Overfill, S::WrongTotals],
            "a trade that it did not get",
        )],
    ),
];

#[test]
fn each_fault_fails_its_scenarios_and_no_other_in_every_version_pair() {
    let mut wrong = Vec::new();
    let mut found = BTreeSet::new();
    for pair in pairs() {
        for (slip, expected) in SLIPS {
            for scenario in judged() {
                let (v, wire) = run(pair, scenario, *slip, Style::Forwards);
                let reason = expected.iter().find(|(list, _)| list.contains(&scenario));
                let right = match reason {
                    Some((_, text)) => {
                        !v.pass
                            && v.declined == (*text == EARLY)
                            && text.split('|').any(|t| v.reason.contains(t))
                    }
                    None => v.pass,
                };
                let open = open_orders(&wire);
                // The older groups do not close the order of a failed script.
                if !right || scenario.is_faulty() && !open.is_empty() {
                    wrong.push(format!(
                        "{pair:?} {slip:?} {scenario:?} {open:?}: {}",
                        v.reason
                    ));
                }
                found.extend(reason.filter(|(_, text)| *text != EARLY).map(|_| scenario));
            }
        }
    }
    assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
    assert_eq!(found, judged().collect(), "a scenario finds no fault");
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(400))]
    /// Each leg keeps its order, and the legs do not wait for each other.
    #[test]
    fn the_time_between_the_legs_does_not_change_the_verdict(
        seed in proptest::prelude::any::<u64>(),
        scenario in proptest::sample::select(judged().collect::<Vec<_>>()),
        slip in proptest::sample::select(
            SLIPS.iter().map(|(slip, _)| *slip).chain([Slip::None; 8]).collect::<Vec<_>>()
        ),
        style in proptest::sample::select(Style::ALL.to_vec()),
        pair in proptest::sample::select(pairs().collect::<Vec<_>>()),
    ) {
        let play = |delays: &mut dyn FnMut() -> u64| {
            let mut oms = Oms::new(pair[0], pair[1], Fault::None);
            (oms.desk.slip, oms.desk.style) = (slip, style);
            simulate_oms(&options(pair[0], pair[1]), scenario, oms, delays, |_, _, _| {}).0
        };
        let fixed = play(&mut || 0);
        let mut state = seed | 1;
        let random = play(&mut || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % 40
        });
        proptest::prop_assert_eq!(
            (random.pass, random.declined), (fixed.pass, fixed.declined),
            "{} / {}", random.reason, fixed.reason
        );
    }
}

/// Runs a scenario in FIX 4.4 with changed options.
fn run_with(
    scenario: Scenario,
    slip: Slip,
    style: Style,
    change: impl Fn(&mut Options),
) -> Verdict {
    let mut options = options(Version::Fix44, Version::Fix44);
    change(&mut options);
    let mut oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
    (oms.desk.slip, oms.desk.style) = (slip, style);
    simulate_oms(&options, scenario, oms, || 0, |_, _, _| {}).0
}

#[test]
fn the_profile_chooses_who_refuses_a_faulty_request() {
    for scenario in [S::ZeroQuantity, S::MissingSide, S::RestrictedInstrument] {
        let v = run_with(scenario, Slip::TakesOrder, Style::Forwards, |o| {
            o.oms_refuses = Some(false);
        });
        assert!(v.pass, "{scenario:?}: {}", v.reason);
        assert!(v.reason.contains("left the order"), "{}", v.reason);
    }
    for scenario in [S::OffTickPrice, S::CancelCanceledOrder, S::ReplaceTooLate] {
        let v = run_with(scenario, Slip::None, Style::Forwards, |o| {
            o.oms_refuses = Some(true);
        });
        assert!(!v.pass && !v.declined, "{scenario:?}: {}", v.reason);
        assert!(v.reason.contains("The OMS must refuse"), "{}", v.reason);
        let v = run_with(scenario, Slip::None, Style::Refuses, |o| {
            o.oms_refuses = Some(true);
        });
        assert!(v.pass, "{scenario:?}: {}", v.reason);
    }
}

#[test]
fn a_person_can_leave_a_request_open_but_not_an_order() {
    for scenario in REQUESTS {
        let v = run_with(*scenario, Slip::IgnoresRequest, Style::Refuses, |o| {
            o.people_ms = Some(9_000);
        });
        assert!(!v.pass && v.declined, "{scenario:?}: {}", v.reason);
    }
    for scenario in ORDERS {
        let v = run_with(*scenario, Slip::IgnoresOrder, Style::Refuses, |o| {
            o.people_ms = Some(9_000);
        });
        assert!(!v.pass && !v.declined, "{scenario:?}: {}", v.reason);
    }
}

#[test]
fn a_reaction_that_a_person_should_see_is_a_note() {
    for (scenario, style, text) in [
        (S::Overfill, Style::Parks, "did not pass a real trade on"),
        (S::FillAfterCancel, Style::Disputes, "did not pass a real"),
        (S::WrongTotals, Style::TrustsTotals, "wrong CumQty"),
        (S::ResentKnownOrder, Style::RejectsCopy, "as a duplicate"),
    ] {
        let v = run_with(scenario, Slip::None, style, |_| {});
        assert!(v.pass, "{scenario:?}: {}", v.reason);
        assert!(
            v.notes.iter().any(|note| note.contains(text)),
            "{scenario:?}: {:?}",
            v.notes
        );
    }
    let v = run_with(S::Overfill, Slip::None, Style::Disputes, |_| {});
    assert!(v.reason.contains("DontKnowTrade (35=Q)"), "{}", v.reason);
}

#[test]
fn a_correct_step_that_fails_before_the_fault_is_no_verdict_on_the_fault() {
    let options = options(Version::Fix44, Version::Fix44);
    let lost = |scenario, exec_type: &'static str| {
        let oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
        let change = |leg, msg: &mut Msg, _: usize| {
            if leg == Leg::Client && msg.get(150) == Some(exec_type) {
                "0".clone_into(&mut msg.kind);
            }
        };
        let (verdict, _, wire) = simulate_oms(&options, scenario, oms, || 0, change);
        assert_eq!(open_orders(&wire), Vec::<String>::new());
        verdict
    };
    let v = lost(S::FillAfterExpire, "C");
    assert!(!v.pass && v.declined, "{}", v.reason);
    assert!(
        v.reason.contains("No ExecutionReport Expire"),
        "{}",
        v.reason
    );
    // The same loss after the fault is a failure.
    let v = lost(S::RepeatedFill, "F");
    assert!(!v.pass && v.declined, "{}", v.reason);
    let v = lost(S::ZeroQuantity, "0");
    assert!(!v.pass && !v.declined, "{}", v.reason);
}

#[test]
fn a_fill_after_a_cancel_can_name_the_order_or_the_cancel() {
    for (id, right) in [("T-0-C1", true), ("T-0-C3", true), ("T-0-C2", false)] {
        let options = options(Version::Fix44, Version::Fix44);
        let oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
        let rename = |leg, msg: &mut Msg, _: usize| {
            if leg == Leg::Client && msg.get(150) == Some("F") && msg.get(39) == Some("4") {
                super::set(&mut msg.fields, 11, id.to_owned());
            }
        };
        let v = simulate_oms(&options, S::FillAfterCancel, oms, || 0, rename).0;
        assert_eq!(v.pass, right, "{id}: {}", v.reason);
    }
}

#[test]
fn the_setup_check_of_a_faulty_scenario_sends_no_fault_and_can_fail() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::preflight(&options, S::RepeatedFillPossResend, 0);
    let mut sent = Vec::new();
    let mut now = 0;
    while !run.done(now) {
        sent.extend(run.poll(now));
        now += 1;
    }
    assert_eq!(sent.len(), 1);
    assert!(!run.verdict().pass && !run.verdict().declined);
}

/// A fault with other values would test something else. `faults.txt` also has the correct orders
/// of one scenario, because its second order must differ from the first one.
#[test]
fn each_faulty_message_has_the_fault_of_its_scenario() {
    const TAGS: [u32; 18] = [
        97, 11, 41, 17, 19, 150, 39, 40, 54, 55, 38, 44, 32, 31, 14, 151, 6, 434,
    ];
    let mut table = String::new();
    for scenario in faulty() {
        let pair = [Version::Fix44; 2];
        let (_, wire) = run(pair, scenario, Slip::None, Style::Refuses);
        let steps = scenario.steps();
        let sent = wire.iter().filter(|(_, _, sent, _)| *sent);
        let steps = steps
            .iter()
            .filter(|step| !matches!(step, Step::Fresh | Step::Answer));
        for ((_, _, _, msg), step) in sent.zip(steps) {
            if step.is_faulty()
                || *step == Step::Client(Request::New) && scenario == S::LateAckFilled
            {
                let fields = TAGS
                    .into_iter()
                    .filter_map(|tag| Some((tag, msg.get(tag)?)));
                let fields: Vec<_> = fields
                    .map(|(tag, value)| format!("{tag}={value}"))
                    .collect();
                table += &[&format!("{scenario:?} {}", msg.kind), &fields.join(" ")]
                    .map(String::as_str)
                    .join(" ");
                table.push('\n');
            }
        }
    }
    assert_eq!(table, include_str!("faults.txt"), "{table}");
}

/// Runs a scenario in FIX 4.4 and changes the messages of the OMS on one leg.
fn vary(
    scenario: Scenario,
    style: Style,
    side: Leg,
    kind: &str,
    change: impl Fn(&mut Msg),
) -> (Verdict, Vec<Wire>) {
    let mut options = options(Version::Fix44, Version::Fix44);
    if scenario == S::MissingSide {
        options.oms_refuses = Some(false);
    }
    let mut oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
    oms.desk.style = style;
    if scenario == S::MissingSide {
        oms.desk.slip = Slip::TakesOrder;
    }
    let changed = |leg, msg: &mut Msg, _: usize| {
        if leg == side && msg.kind == kind {
            change(msg);
        }
    };
    let (verdict, _, wire) = simulate_oms(&options, scenario, oms, || 0, changed);
    (verdict, wire)
}

type Row = (
    Scenario,
    Style,
    Leg,
    &'static str,
    &'static str,
    &'static [(u32, &'static str)],
    &'static str,
);

/// Each row changes the messages of one kind on one leg: to the client those with one ExecType
/// (150), to the venue the first or the second one. An empty value
/// removes the field, an empty ExecType means each message, and an empty text means a pass.
#[test]
#[allow(clippy::too_many_lines)] // One table.
fn one_different_field_changes_the_verdict_only_if_it_is_wrong() {
    use Leg::{Client as C, Venue as V};
    const PASS: &str = "";
    let known = S::ResentKnownOrder;
    let copy = S::RepeatedFill;
    let used = S::DuplicateIdClosed;
    #[rustfmt::skip]
    let table: &[Row] = &[
        // The order that the OMS leaves to the venue.
        (S::OffTickPrice, Style::Forwards, V, "D", "1", &[(59, "1")], "TimeInForce (59)"),
        (S::OffTickPrice, Style::Forwards, V, "D", "1", &[(59, "")], PASS),
        (S::MissingSide, Style::Forwards, V, "D", "1", &[(54, "1")], "chose a side"),
        (S::MissingSide, Style::Forwards, V, "D", "1", &[(55, "IBM")], "Symbol (55)"),
        // The replace below CumQty. An OMS can limit it to CumQty, and to nothing else.
        (S::ReplaceBelowCumQty, Style::Forwards, V, "G", "1", &[(38, "40")], PASS),
        (S::ReplaceBelowCumQty, Style::Forwards, V, "G", "1", &[(38, "41")], "OrderQty (38)"),
        // The quantity of a cancel, held or not.
        (S::CancelCanceledOrder, Style::Forwards, V, "F", "2", &[(38, "77")], "OrderQty (38)"),
        (S::CancelWhileReplacePending, Style::Holds, V, "F", "1", &[(38, "77")], "OrderQty (38)"),
        (S::CancelUnknownOrder, Style::Forwards, V, "F", "1", &[(38, "")], PASS),
        (S::CancelUnknownOrder, Style::Forwards, V, "F", "1", &[(38, "77")], "OrderQty (38)"),
        (S::ReplaceUnknownOrder, Style::Forwards, V, "G", "1", &[(38, "")], "OrderQty (38)"),
        // What the OMS tells the venue about a report. E3 is the overfill.
        (S::Overfill, Style::Disputes, V, "Q", "1", &[(17, "T-0-E2")], "Unexpected 35=Q"),
        (S::Overfill, Style::Disputes, V, "Q", "1", &[(17, "")], PASS),
        (S::Overfill, Style::Disputes, V, "Q", "1", &[(35, "j")], PASS),
        (S::Overfill, Style::Disputes, V, "Q", "1", &[(35, "j"), (379, "T-0-E2")], "Unexpected 35=j"),
        // The refusal of an order.
        (S::ZeroQuantity, Style::RefusesWithJ, C, "j", "", &[(379, "")], PASS),
        (S::ZeroQuantity, Style::RefusesWithJ, C, "j", "", &[(379, ""), (372, "F")], "Unexpected"),
        (S::ZeroQuantity, Style::RefusesWithJ, C, "j", "", &[(379, "OTHER")], "Unexpected"),
        (S::ZeroQuantity, Style::RefusesWith3, C, "3", "", &[(372, "")], PASS),
        (S::ZeroQuantity, Style::RefusesWith3, C, "3", "", &[(372, "F")], "Unexpected"),
        (S::ZeroQuantity, Style::Refuses, C, "8", "8", &[(35, "9")], "answered the order with"),
        // A used ClOrdID also names the first order, so its state is right.
        (used, Style::Refuses, C, "8", "8", &[(39, "2"), (14, "100"), (151, "0"), (6, "10.25")], PASS),
        (used, Style::Refuses, C, "8", "8", &[(39, "1"), (14, "100"), (151, "0"), (6, "10.25")], "OrdStatus"),
        (used, Style::Refuses, C, "8", "8", &[(39, "2"), (14, "90"), (151, "0"), (6, "10.25")], "OrdStatus"),
        (used, Style::Refuses, C, "8", "8", &[(39, "2"), (14, "100"), (151, "9"), (6, "10.25")], "OrdStatus"),
        (used, Style::Refuses, C, "8", "8", &[(39, "2"), (14, "100"), (151, "0"), (6, "9")], "OrdStatus"),
        (S::DuplicateIdOpen, Style::Refuses, C, "8", "8", &[(39, "0"), (151, "100")], PASS),
        (S::ZeroQuantity, Style::Refuses, C, "8", "8", &[(39, "0"), (151, "100")], "OrdStatus"),
        // The refusal of a cancel.
        (S::CancelUnknownOrder, Style::Refuses, C, "9", "", &[(39, "4")], PASS),
        (S::CancelUnknownOrder, Style::Refuses, C, "9", "", &[(39, "0")], "OrdStatus (39)"),
        (S::CancelWhileReplacePending, Style::Refuses, C, "9", "", &[(39, "0")], PASS),
        (S::CancelWhileReplacePending, Style::RefusesLate, C, "9", "", &[(39, "4")], "OrdStatus (39)"),
        (S::CancelWhileReplacePending, Style::Holds, C, "9", "", &[(41, "OTHER")], "OrigClOrdID (41)"),
        (S::CancelCanceledOrder, Style::Forwards, C, "9", "", &[(102, "77")], "CxlRejReason (102)"),
        (S::CancelCanceledOrder, Style::Forwards, C, "9", "", &[(37, "OTHER")], "OrderID (37)"),
        (S::CancelTooLate, Style::Forwards, C, "9", "", &[(37, "OTHER")], "OrderID (37)"),
        (S::CancelTooLate, Style::Forwards, C, "9", "", &[(37, "NONE")], PASS),
        (S::ReplaceTooLate, Style::Forwards, C, "9", "", &[(37, "OTHER")], "OrderID (37)"),
        (S::CancelRejectedOrder, Style::Forwards, C, "9", "", &[(37, "OTHER")], PASS),
        // A held cancel shows in the state of the order.
        (S::CancelWhileReplacePending, Style::Holds, C, "8", "5", &[(39, "6")], PASS),
        (S::CancelWhileReplacePending, Style::Holds, C, "8", "5", &[(39, "E")], "OrdStatus (39)"),
        (S::Overfill, Style::Holds, C, "8", "H", &[(39, "6")], "OrdStatus (39)"),
        // A pending report before the refusal is a note, and a fill is not.
        (S::ReplaceBelowCumQty, Style::PendingFirst, C, "8", "E", &[(150, "I"), (39, "1"), (11, "T-0-C1")], "Unexpected"),
        // The state after a PossResend copy.
        (known, Style::ReportsState, C, "8", "I", &[(17, "0")], PASS),
        (known, Style::ReportsState, C, "8", "I", &[(17, "")], "ExecID (17)"),
        (known, Style::ReportsState, C, "8", "I", &[(14, "50")], "CumQty (14)"),
        (known, Style::ReportsState, C, "8", "I", &[(11, "OTHER")], "ClOrdID (11)"),
        (known, Style::RejectsCopy, C, "8", "8", &[(11, "OTHER")], "ClOrdID (11)"),
        // The state after a repeated fill.
        (copy, Style::ReportsState, C, "8", "I", &[(150, "6"), (39, "6")], PASS),
        (copy, Style::ReportsState, C, "8", "I", &[(150, "8")], "contradicts itself"),
        (copy, Style::ReportsState, C, "8", "I", &[(150, "4")], "contradicts itself"),
        (copy, Style::ReportsState, C, "8", "I", &[(35, "j")], "Unexpected"),
        (copy, Style::ReportsState, C, "8", "I", &[(35, "9")], "Unexpected"),
    ];
    for (scenario, style, leg, kind, exec_type, fields, text) in table {
        let seen = std::cell::Cell::new(0);
        let (v, _) = vary(*scenario, *style, *leg, kind, |msg| {
            seen.set(seen.get() + 1);
            let place = seen.get().to_string();
            let chosen = if *leg == V {
                Some(place.as_str())
            } else {
                msg.get(150)
            };
            if !exec_type.is_empty() && chosen != Some(exec_type) {
                return;
            }
            for (tag, value) in *fields {
                match (*tag, *value) {
                    (35, kind) => kind.clone_into(&mut msg.kind),
                    (tag, "") => msg.fields.retain(|(t, _)| *t != tag),
                    (tag, value) => super::set(&mut msg.fields, tag, value.to_owned()),
                }
            }
        });
        let name = format!("{scenario:?} {style:?} {fields:?}: {}", v.reason);
        if text.is_empty() {
            assert!(v.pass, "{name}");
        } else {
            // A correct step that fails first would test nothing here.
            assert!(!v.pass && !v.declined, "{name}");
            assert!(text.split('|').any(|t| v.reason.contains(t)), "{name}");
        }
    }
}

#[test]
fn the_reason_of_a_pass_says_what_the_oms_did() {
    for (scenario, style, text) in [
        (
            S::RepeatedFill,
            Style::Forwards,
            "ignored the repeated fill",
        ),
        (
            S::RepeatedFill,
            Style::ReportsState,
            "reported the right state",
        ),
        (
            S::RepeatedFill,
            Style::RepeatsReport,
            "with its first ExecID",
        ),
        (
            S::RepeatedFill,
            Style::RefusesWithJ,
            "BusinessMessageReject (35=j)",
        ),
        (
            S::RepeatedFill,
            Style::RefusesWith3,
            "the venue with Reject (35=3)",
        ),
        (
            S::ZeroQuantity,
            Style::RefusesWith3,
            "with Reject (35=3) 373=5",
        ),
        (
            S::CancelCanceledOrder,
            Style::Forwards,
            "relayed the reject",
        ),
    ] {
        let v = run_with(scenario, Slip::None, style, |_| {});
        assert!(v.pass && v.reason.contains(text), "{text}: {}", v.reason);
    }
    let v = run_with(
        S::ReplaceBelowCumQty,
        Slip::None,
        Style::PendingFirst,
        |_| {},
    );
    let pending = v
        .notes
        .iter()
        .filter(|n| n.contains("Extra pending report"));
    assert_eq!(pending.count(), 1, "{:?}", v.notes);
}

#[test]
fn only_a_cancel_or_a_replace_waits_for_a_person() {
    let mut options = options(Version::Fix44, Version::Fix44);
    options.people_ms = Some(9_000);
    for (scenario, end) in [(S::ZeroQuantity, 1_000), (S::CancelUnknownOrder, 9_000)] {
        let mut run = Run::new(&options, scenario, 0);
        let mut now = 0;
        while !run.done(now) {
            run.poll(now);
            now += 1;
        }
        assert!((end..end + 2_000).contains(&now), "{scenario:?} {now}");
    }
}

#[test]
fn the_script_reads_the_answer_to_the_cancel_of_a_failed_order() {
    let pair = [Version::Fix44; 2];
    let (v, wire) = run(pair, S::DuplicateIdOpen, Slip::AcksOrder, Style::Forwards);
    assert!(!v.pass);
    let (_, leg, sent, last) = wire.last().unwrap();
    assert_eq!((*leg, *sent, last.get(39)), (Leg::Client, false, Some("4")));
}

#[test]
fn a_faulty_report_has_the_venue_tags_of_the_profile() {
    let mut options = options(Version::Fix44, Version::Fix44);
    options.venue_extra = vec![profile::TagValue::new(9100, "VENUE")];
    for scenario in faulty() {
        let oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
        let (_, sent, _) = simulate_oms(&options, scenario, oms, || 0, |_, _, _| {});
        for out in sent.iter().filter(|out| out.leg == Leg::Venue) {
            let tags = out.fields.iter().filter(|(tag, _)| *tag == 9100);
            assert_eq!(tags.count(), 1, "{scenario:?} {out:?}");
        }
    }
}

/// The venue must close an order that it cannot name, and a message that FIXTester cannot send
/// would stop the whole run.
#[test]
fn an_order_with_an_id_that_fixtester_cannot_send_back_is_closed() {
    let of = |wire: &[Wire], sent, test: fn(&Msg) -> bool| {
        let msgs = wire.iter().filter(|w| w.1 == Leg::Venue && w.2 == sent);
        msgs.filter(|w| test(&w.3)).count()
    };
    for scenario in faulty() {
        for style in [Style::Forwards, Style::Refuses] {
            for tag in [11, 54, 55] {
                for value in [None, Some("caf\u{e9}")] {
                    let change = |msg: &mut Msg| match value {
                        Some(value) => set(&mut msg.fields, tag, value.into()),
                        None => msg.fields.retain(|(t, _)| *t != tag),
                    };
                    let (v, wire) = vary(scenario, style, Leg::Venue, "D", change);
                    let case = format!("{scenario:?} {style:?} {tag}={value:?}: {}", v.reason);
                    assert!(!v.pass, "{case}");
                    let orders = of(&wire, false, |m| m.kind == "D");
                    let closed = of(&wire, true, |m| m.kind == "8" && m.get(151) == Some("0"));
                    assert!(closed >= orders, "{case}: {closed} of {orders}");
                }
            }
        }
    }
}

#[test]
fn a_dispute_of_a_correct_trade_is_no_reaction_to_a_faulty_report() {
    let filled_at_the_end = |scenario: &Scenario| {
        let steps = scenario.steps();
        let odd = steps.iter().position(|step| matches!(step, Step::Odd(_)));
        odd.is_some() && steps.ends_with(&[Step::Venue(script::Reply::Fill(script::Part::Rest))])
    };
    let scenarios: Vec<_> = faulty().filter(filled_at_the_end).collect();
    assert!(
        scenarios.contains(&S::RepeatedFill) && scenarios.len() > 8,
        "{scenarios:?}"
    );
    for pair in pairs() {
        for &scenario in &scenarios {
            let (v, _) = run(pair, scenario, Slip::DisputesLastTrade, Style::Refuses);
            let case = format!("{pair:?} {scenario:?}: {}", v.reason);
            assert!(
                !v.pass && !v.declined && v.reason.contains("35=Q"),
                "{case}"
            );
        }
    }
}

#[test]
fn the_relay_of_a_reject_keeps_the_venue_tags_of_the_profile() {
    for scenario in [
        S::CancelTooLate,
        S::ReplaceTooLate,
        S::CancelUnknownOrder,
        S::OffTickPrice,
    ] {
        let mut options = options(Version::Fix44, Version::Fix44);
        options.venue_extra = vec![profile::TagValue::new(9100, "VENUE")];
        let differences = |keeps: bool| {
            let mut oms = Oms::new(Version::Fix44, Version::Fix44, Fault::None);
            oms.desk.style = Style::Forwards;
            let change = |leg, msg: &mut Msg, _: usize| {
                let reject = msg.kind == "9" || msg.get(150) == Some("8");
                if leg == Leg::Client && reject && !keeps {
                    msg.fields.retain(|(tag, _)| *tag != 9100);
                }
            };
            let (v, ..) = simulate_oms(&options, scenario, oms, || 0, change);
            assert!(v.pass, "{scenario:?}: {}", v.reason);
            v.differences.iter().filter(|d| d.key == "9100").count()
        };
        assert_eq!(
            (differences(true), differences(false)),
            (0, 1),
            "{scenario:?}"
        );
    }
}
