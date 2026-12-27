//! The rules of an outage one by one. `outage_tests` plays whole outages.
use super::super::Difference;
use super::super::tests::options;
use super::*;
use std::collections::HashSet;

const LIMITS: Limits = Limits {
    reconnect_ms: 5_000,
    restart_ms: 9_000,
};
const UP: [Link; 2] = [Link::Up; 2];
const CLIENT_LOST: [Link; 2] = [Link::Between, Link::Up];
const VENUE_LOST: [Link; 2] = [Link::Up, Link::Between];

fn set_up() -> Vec<Options> {
    orders(&options(Version::Fix44, Version::Fix44))
}

/// Every order is acknowledged and has the ClOrdIDs C0 and V0, C1 and V1, and so on.
fn case(kind: Break, all: &[Options]) -> Case<'_> {
    let mut case = Case::new(kind, &SCRIPTS, all, 0, LIMITS);
    case.mix.turns.clear();
    for (index, run) in case.mix.runs.iter_mut().enumerate() {
        run.order.client.start(&format!("C{index}"));
        run.order.venue.start(&format!("V{index}"));
    }
    case
}

fn msg(kind: &str, fields: &[(u32, &str)]) -> Msg {
    Msg {
        kind: kind.into(),
        fields: fields.iter().map(|(t, v)| (*t, (*v).to_owned())).collect(),
    }
}

#[test]
fn each_outage_has_its_title_and_its_legs() {
    let titles: HashSet<_> = Outage::ALL.iter().map(|one| one.title()).collect();
    assert_eq!(titles.len(), Outage::ALL.len());
    assert!(titles.iter().all(|title| title.contains(' ')));
    let every = [Outage::All, Outage::Restart].map(Outage::breaks).concat();
    let titles: HashSet<_> = every.iter().map(|one| one.title()).collect();
    assert_eq!((every.len(), titles.len()), (5, 5));
    assert!(titles.iter().all(|title| title.contains(' ')));
    let legs = |outage: Outage| -> Vec<Vec<Leg>> {
        outage.breaks().iter().map(|b| b.legs().collect()).collect()
    };
    let (client, venue) = (Leg::Client, Leg::Venue);
    let both = vec![vec![client, venue], vec![venue, client]];
    assert_eq!(legs(Outage::Client), [[client]]);
    assert_eq!(legs(Outage::Venue), [[venue]]);
    assert_eq!(legs(Outage::Both), both);
    assert_eq!(legs(Outage::RestartCommand), [[client, venue]]);
    let quantities: HashSet<_> = set_up().iter().map(|one| one.qty).collect();
    assert_eq!(quantities.len(), SCRIPTS.len());
}

#[test]
fn a_gap_fill_moves_the_next_number_only_from_its_own_place() {
    let mut wire = Wire::default();
    let mut read = |kind, fields: &[(u32, &str)]| {
        wire.read(Leg::Client, &msg(kind, fields));
        (wire.next, wire.skipped.clone(), wire.asked)
    };
    assert_eq!(read("0", &[(34, "9")]), (Some(10), vec![], false));
    // A gap fill after a gap waits. One in its place moves the number.
    let after = [(34, "12"), (36, "15"), (123, "Y")];
    assert_eq!(read("4", &after), (Some(10), vec![], false));
    let here = [(34, "10"), (36, "15"), (123, "Y")];
    assert_eq!(read("4", &here), (Some(15), vec![], false));
    // The reset mode ignores MsgSeqNum.
    assert_eq!(
        read("4", &[(34, "3"), (36, "20")]),
        (Some(20), vec![], false)
    );
    // A ResendRequest and a skipped range say something only on a new connection.
    assert_eq!(read("2", &[(34, "20")]), (Some(21), vec![], false));
    assert_eq!(read("A", &[(34, "30")]), (Some(21), vec![], false));
    let nothing = [(34, "21"), (36, "21"), (123, "Y")];
    assert_eq!(read("4", &nothing), (Some(21), vec![], false));
    let skip = [(34, "21"), (36, "26"), (123, "Y")];
    assert_eq!(read("4", &skip), (Some(26), vec![(21, 25)], false));
    let ask = [(34, "26")];
    assert_eq!(read("2", &ask), (Some(27), vec![(21, 25)], true));
}

/// The OMS sent every number up to that of its Logon before, so each one is a repeat.
#[test]
fn a_number_up_to_the_logon_needs_poss_dup_flag_and_orig_sending_time() {
    let read = |seq: &str, repeat: &[(u32, &str)]| {
        let mut wire = Wire {
            next: Some(seq.parse().unwrap()),
            logon: Some(12),
            ..Wire::default()
        };
        wire.read(Leg::Client, &msg("8", &[&[(34, seq)], repeat].concat()))
    };
    for seq in ["11", "12"] {
        for repeat in [&[][..], &[(43, "Y")], &[(122, "20260101-00:00:00")]] {
            assert!(
                matches!(read(seq, repeat), Seen::Fault(_)),
                "{seq} {repeat:?}"
            );
        }
        let both = [(43, "Y"), (122, "20260101-00:00:00")];
        assert!(matches!(read(seq, &both), Seen::Deliver));
    }
    assert!(matches!(read("13", &[]), Seen::Deliver));
}

#[test]
fn an_outage_goes_through_its_phases_in_time() {
    let all = set_up();
    let mut case = case(Break::BothClientFirst, &all);
    let away = [Link::Away; 2];
    case.phase = Phase::Falling(5_000);
    assert_eq!(case.poll(1_000, [Link::Away, Link::Up]), []);
    assert_eq!(case.phase, Phase::Falling(5_000));
    case.poll(1_000, away);
    assert_eq!(case.phase, Phase::Away(1_500));
    // The venue goes on in this time.
    let turns = std::mem::take(&mut case.mix.turns);
    let count = |index| turns.iter().filter(|turn| **turn == index).count();
    let steps: Vec<_> = (0..ORDERS).map(count).collect();
    assert_eq!(steps, SCRIPTS.map(|script| script.away));

    case.poll(1_499, away);
    assert_eq!(case.phase, Phase::Away(1_500));
    assert_eq!(case.poll(1_500, away), [Act::Up(Leg::Client)]);
    assert_eq!(case.phase, Phase::Returning(0, 6_500));
    let client_up = [Link::Up, Link::Away];
    assert_eq!(case.poll(2_000, client_up), [Act::Up(Leg::Venue)]);
    assert_eq!(case.phase, Phase::Returning(1, 7_000));
    // The venue leg is back, but the client leg dropped again.
    case.poll(2_100, CLIENT_LOST);
    assert_eq!(case.phase, Phase::Returning(1, 7_000));
    assert!(!case.resumed());
    case.poll(2_200, UP);
    assert_eq!(case.phase, Phase::Recovering(2_700, 7_200));
    assert!(case.resumed());

    // Each message of the OMS starts the quiet time again.
    case.received(Leg::Client, &msg("0", &[(34, "9")]), false, 2_600);
    assert_eq!(case.phase, Phase::Recovering(3_100, 7_200));
    case.poll(3_099, UP);
    assert_eq!(case.phase, Phase::Recovering(3_100, 7_200));
    case.poll(3_100, UP);
    assert_eq!(case.phase, Phase::After);
    assert!(case.resumed());
    assert_eq!(case.stopped(), None);
}

#[test]
fn an_oms_that_never_gets_quiet_does_not_hold_the_test() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    case.phase = Phase::Recovering(9_000, 6_000);
    case.poll(5_999, UP);
    assert_eq!(case.phase, Phase::Recovering(9_000, 6_000));
    case.poll(6_000, UP);
    assert_eq!(case.phase, Phase::After);
}

#[test]
fn after_the_outage_each_order_gets_its_remaining_steps_and_one_turn_to_end() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    case.resume(0);
    for (index, script) in SCRIPTS.iter().enumerate() {
        let done = script.before + script.flight + script.away;
        let turns = case.mix.turns.iter().filter(|turn| **turn == index);
        assert_eq!(turns.count() + done, script.steps.len() + 1, "{index}");
    }
}

#[test]
fn a_leg_that_does_not_return_stops_the_test() {
    let all = set_up();
    let stops = |phase, links, at: u64, reason: &str| {
        let mut case = case(Break::ClientLeg, &all);
        case.phase = phase;
        // The first poll sees the loss, and the last one before the limit still waits.
        for now in [at - 5_000, at - 1] {
            case.poll(now, links);
            assert_eq!(case.stopped(), None, "{phase:?} {now}");
            assert!(!case.done(now));
        }
        case.poll(at, links);
        let stopped = case.stopped().unwrap();
        assert!(stopped.contains(reason), "{stopped}");
        assert!(case.done(at));
    };
    let again = "dropped a leg again";
    let absent = "did not log on again on the client leg within 5000 ms";
    stops(Phase::Returning(0, 7_000), CLIENT_LOST, 7_000, absent);
    let other = "did not log on again on the other leg";
    stops(Phase::Returning(0, 7_000), VENUE_LOST, 7_000, other);
    stops(Phase::After, VENUE_LOST, 6_000, again);
    stops(Phase::Recovering(9_000, 9_000), CLIENT_LOST, 6_000, again);

    // A leg that is back in time starts the limit again.
    let mut back = case(Break::ClientLeg, &all);
    back.phase = Phase::After;
    for (now, links) in [(1_000, CLIENT_LOST), (5_900, UP), (6_100, CLIENT_LOST)] {
        back.poll(now, links);
    }
    assert_eq!((back.stopped(), back.lost), (None, Some(6_100)));

    // An OMS that restarts again and again is never away for that long.
    let mut flaps = case(Break::ClientLeg, &all);
    flaps.phase = Phase::After;
    for drop in 1..=u64::from(DROPS_MAX) {
        for (at, links) in [(0, CLIENT_LOST), (50, CLIENT_LOST), (100, UP)] {
            flaps.poll(drop * 1_000 + at, links);
        }
        assert_eq!(flaps.stopped(), None, "{drop}");
    }
    flaps.poll(9_000, VENUE_LOST);
    let stopped = flaps.stopped().unwrap();
    assert!(stopped.contains("dropped a leg 6 times"), "{stopped}");

    let mut early = case(Break::ClientLeg, &all);
    early.poll(0, VENUE_LOST);
    let stopped = early.stopped().unwrap();
    assert!(stopped.contains("before the outage"), "{stopped}");
}

#[test]
fn a_sequence_fault_leaves_time_to_close_the_orders() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    case.mix.runs[0].end = Some(7);
    case.phase = Phase::After;
    case.received(Leg::Client, &msg("0", &[(34, "9")]), false, 100);
    case.received(Leg::Client, &msg("0", &[(34, "4")]), false, 100);
    assert!(case.fault.as_ref().unwrap().0.contains("MsgSeqNum 4"));
    // An order that was over keeps its result.
    let abandoned: Vec<_> = case.mix.runs.iter().map(|run| run.abandoned).collect();
    assert_eq!(abandoned[..2], [false, true]);
    assert!(case.mix.runs.iter().all(|run| run.end.is_some()));

    // A lost leg says nothing more then.
    for run in &mut case.mix.runs {
        run.end = None;
    }
    case.poll(200, CLIENT_LOST);
    assert_eq!((case.stopped(), case.lost), (None, None));
    assert!(!case.done(100 + TIDY_MS - 1));
    assert!(case.done(100 + TIDY_MS));
}

#[test]
fn a_new_connection_has_no_logon_yet() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    case.wires[0].logon = Some(5);
    case.wires[1].logon = Some(6);
    case.opened(Leg::Client);
    assert_eq!(
        case.wires.each_ref().map(|wire| wire.logon),
        [None, Some(6)]
    );
}

#[test]
fn a_late_message_about_an_earlier_test_blames_no_order() {
    let all = set_up();
    for late in [true, false] {
        let mut case = case(Break::ClientLeg, &all);
        let report = msg("8", &[(34, "9"), (11, "OLD"), (150, "2"), (39, "2")]);
        case.received(Leg::Client, &report, late, 0);
        let mut inboxes = case.mix.runs.iter().flat_map(|run| &run.inbox);
        assert_eq!(inboxes.any(|inbox| !inbox.is_empty()), !late);
    }
}

#[test]
fn the_venue_answers_an_oms_that_asks_for_the_state_of_its_order() {
    let all = set_up();
    let mut case = case(Break::VenueLeg, &all);
    let ask = msg("H", &[(34, "9"), (11, "V1"), (55, "ACME"), (54, "1")]);
    case.received(Leg::Venue, &ask, false, 0);
    let [client, venue] = &case.held;
    assert_eq!((client.len(), venue.len()), (0, 1));
    let answer = &venue[0];
    let get = |tag| super::super::tests::get(&answer.fields, tag);
    assert_eq!(
        (answer.kind, get(11), get(150)),
        ("8", Some("V1"), Some("I"))
    );
    assert!(case.notes[0].contains("asked the venue for the state of the order for 110"));
}

#[test]
fn only_a_repeat_with_poss_resend_is_lawful() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    case.mix.runs[1].client_execs = vec!["E1".into(), "E2".into()];
    let mut lawful = |leg, kind, fields: &[(u32, &str)]| case.lawful(leg, &msg(kind, fields), 0);
    let (client, venue) = (Leg::Client, Leg::Venue);
    assert!(lawful(venue, "D", &[(11, "V1"), (97, "Y")]));
    assert!(!lawful(venue, "D", &[(11, "V1")]));
    assert!(!lawful(venue, "F", &[(11, "NEW"), (41, "V1"), (97, "Y")]));
    assert!(lawful(client, "8", &[(11, "C1"), (17, "E2"), (97, "Y")]));
    assert!(!lawful(client, "8", &[(11, "C1"), (17, "E3"), (97, "Y")]));
    assert!(!lawful(client, "8", &[(11, "C1"), (17, "E2")]));
}

/// The OMS can cancel an order on its own after the drop, but a cancel that the venue already
/// has is a request sent twice, also for an order that is over.
#[test]
fn only_a_cancel_with_a_new_id_is_one_of_the_oms() {
    let all = set_up();
    for over in [false, true] {
        for (id, own) in [
            ("NEW", true),
            ("\u{fffd}", true),
            ("V1-C", false),
            ("", false),
        ] {
            let mut case = case(Break::VenueLeg, &all);
            case.phase = Phase::After;
            let run = &mut case.mix.runs[1];
            run.order.venue.propose("V1-C");
            run.end = over.then_some(1);
            let cancel = msg("F", &[(11, id), (41, "V1"), (55, "ACME"), (54, "1")]);
            assert_eq!(case.lawful(Leg::Venue, &cancel, 0), own, "{id} {over}");
            assert_eq!(case.held[1].len(), usize::from(own));
            // The live run stops when a message cannot be sent.
            for out in &case.held[1] {
                let fields = out.fields.clone();
                crate::model::Application::new(Version::Fix44, out.kind, fields).unwrap();
            }
        }
    }
}

/// An old state in a status report would hide that the OMS lost an execution.
#[test]
fn a_status_report_cannot_go_back_behind_what_the_client_knows() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    let states = [(0, 110), (30, 80), (50, 60)];
    case.states[1].0 = states.map(|(cum, left)| (cum * SCALE, left * SCALE)).into();
    let report = |cum: &str, left: &str| {
        let fields = [(11, "C1"), (150, "I"), (14, cum), (151, left)];
        msg("8", &fields)
    };
    assert!(case.lawful(Leg::Client, &report("0", "110"), 0));
    case.progressed(
        Leg::Venue,
        &msg("8", &[(11, "V1"), (14, "30"), (151, "80")]),
    );
    assert_eq!(case.states[1].1, 0);
    case.progressed(Leg::Client, &report("30", "80"));
    assert_eq!(case.states[1].1, 1);
    assert!(!case.lawful(Leg::Client, &report("0", "110"), 0));
    assert!(case.lawful(Leg::Client, &report("30", "80"), 0));
    assert!(case.lawful(Leg::Client, &report("50", "60"), 0));
    assert!(!case.lawful(Leg::Client, &report("40", "70"), 0));
    case.progressed(Leg::Client, &report("50", "60"));
    assert_eq!(case.states[1].1, 2);
}

#[derive(Debug, PartialEq)]
enum Says {
    Pass,
    Failed,
    Declined,
}

#[test]
fn the_verdict_depends_on_the_request_that_the_oms_refused() {
    let all = set_up();
    // Order 0 has no request in flight. Order 6 has its cancel in flight.
    for (order, step, refused, phase, says) in [
        (0, 2, true, Phase::After, Says::Declined),
        (0, 3, true, Phase::After, Says::Declined),
        (0, 5, true, Phase::After, Says::Failed),
        (0, 5, false, Phase::After, Says::Declined),
        (0, 5, true, Phase::Before, Says::Declined),
        (0, 7, true, Phase::After, Says::Declined),
        (6, 3, true, Phase::After, Says::Pass),
        (6, 1, true, Phase::After, Says::Declined),
        (6, 3, true, Phase::Before, Says::Declined),
        // A partly filled order waits for a fill in flight, before its cancel.
        (1, 4, true, Phase::After, Says::Pass),
        (1, 6, true, Phase::After, Says::Failed),
    ] {
        let mut case = case(Break::ClientLeg, &all);
        case.phase = phase;
        let run = &mut case.mix.runs[order];
        (run.step, run.refused) = (step, refused);
        run.declined = Some("No.".into());
        let verdict = case.verdict();
        let said = match (verdict.pass, verdict.declined) {
            (true, _) => Says::Pass,
            (false, true) => Says::Declined,
            (false, false) => Says::Failed,
        };
        assert_eq!(
            said, says,
            "{order} {step} {refused} {phase:?}: {verdict:?}"
        );
        let noted = verdict.notes.iter().any(|note| note.contains("No."));
        assert_eq!(noted, says == Says::Pass);
    }
}

#[test]
fn the_same_difference_on_two_orders_counts_once() {
    let all = set_up();
    let mut case = case(Break::ClientLeg, &all);
    let difference = |leg, tag| Difference {
        leg,
        field: String::new(),
        key: u32::to_string(&tag),
        sent: String::new(),
        received: None,
        msg: msg("8", &[]),
    };
    case.mix.runs[0].differences = vec![difference(Leg::Client, 60)];
    case.mix.runs[1].differences = vec![difference(Leg::Client, 60), difference(Leg::Client, 1)];
    case.mix.runs[2].differences = vec![difference(Leg::Venue, 60)];
    let found = case.verdict().differences;
    assert_eq!(found.len(), 3);
}

#[test]
fn a_failure_says_what_the_session_messages_show() {
    let all = set_up();
    let hints = |kind, logon, asked, skipped: &[(u64, u64)]| {
        let mut case = case(kind, &all);
        case.wires[0].skipped = skipped.to_vec();
        (case.wires[1].logon, case.wires[1].asked) = (logon, asked);
        case.hints().join(" ")
    };
    let none = "";
    assert_eq!(hints(Break::ClientLeg, Some(5), false, &[]), none);
    assert_eq!(hints(Break::VenueLeg, None, false, &[]), none);
    assert_eq!(hints(Break::VenueLeg, Some(5), true, &[]), none);
    let silent = hints(Break::VenueLeg, Some(5), false, &[]);
    assert!(silent.contains("no ResendRequest"), "{silent}");
    let skipped = hints(Break::ClientLeg, None, false, &[(10, 14), (20, 20)]);
    assert!(
        skipped.contains("skipped its messages 10 to 14, 20 to 20 with"),
        "{skipped}"
    );
}
