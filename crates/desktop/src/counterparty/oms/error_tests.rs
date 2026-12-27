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
        let Some((names, leaves)) = order.filter(|_| *sent && msg.kind == "8") else {
            continue;
        };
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
                let mut line = format!("{scenario:?} {}", msg.kind);
                for tag in TAGS {
                    if let Some(value) = msg.get(tag) {
                        line += &format!(" {tag}={value}");
                    }
                }
                table += &line;
                table.push('\n');
            }
        }
    }
    assert_eq!(table, include_str!("faults.txt"), "{table}");
}
