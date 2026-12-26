use super::*;
use fixreagent::{Policy, Profile, RecordedMessage};

const V44: Version = Version::Fix44;

/// Messages in time order: `(ms, leg, fields)`. A leg is `C>` (FIXTester sends as the
/// client), `C<`, `V>` or `V<`.
fn check(messages: &[(u64, &str, &str)]) -> Vec<Problem> {
    check_cut(messages, None)
}

fn check_cut(messages: &[(u64, &str, &str)], cut: Option<i64>) -> Vec<Problem> {
    let profile = Profile::standard(fixreagent::Version::Fix44);
    let mut legs = [0, 1].map(|_| Recording::new(&profile, Policy::default(), 0, vec![]));
    for (at, leg, body) in messages {
        let body = format!("{body}|").replace('|', "\x01");
        let raw = format!("8=FIX.4.4\x019={}\x01{body}", body.len());
        let sum = raw.bytes().fold(0u8, u8::wrapping_add);
        let flow = if leg.ends_with('>') {
            Flow::Sent
        } else {
            Flow::Received
        };
        legs[usize::from(leg.starts_with('V'))]
            .push_message(
                *at,
                RecordedMessage::wire(flow, format!("{raw}10={sum:03}\x01").into_bytes()),
            )
            .unwrap();
    }
    let scope = Scope {
        client: V44,
        venue: V44,
        cut,
    };
    correlate(&legs[0], &legs[1], scope)
}

/// `rule/tag` of each problem.
fn rules(problems: &[Problem]) -> Vec<String> {
    problems
        .iter()
        .map(|p| format!("{}/{}", p.rule, p.tag.unwrap()))
        .collect()
}

const NEW: &str = "35=D|34=2|11=C1|55=ACME|54=1|38=100|40=2|44=10|59=0";
const FORWARD: &str = "35=D|34=2|11=V1|55=ACME|54=1|38=100|40=2|44=10.00|59=0";

fn exec(id: &str, exec: &str, kind: &str, status: &str, cum: u64, last: u64) -> String {
    format!(
        "35=8|37=O|11={id}|17={exec}|150={kind}|39={status}|55=ACME|54=1|38=100|14={cum}|151={}|6=10|32={last}|31=10",
        100 - cum
    )
}

#[test]
fn a_remapped_order_passes_and_each_altered_term_is_named() {
    let ack = (
        exec("V1", "e1", "0", "0", 0, 0),
        exec("C1", "x1", "0", "0", 0, 0),
    );
    let run = |forward: &str| {
        check(&[
            (0, "C>", NEW),
            (1, "V<", forward),
            (2, "V>", &ack.0),
            (3, "C<", &ack.1),
        ])
    };
    assert_eq!(rules(&run(FORWARD)), Vec::<String>::new());
    // Day is the default, so an OMS can leave TimeInForce out.
    assert_eq!(
        rules(&run(&FORWARD.replace("|59=0", ""))),
        Vec::<String>::new()
    );
    for (from, to, tag) in [
        ("44=10.00", "44=10.01", 44),
        ("54=1", "54=2", 54),
        ("38=100", "38=10", 38),
        ("55=ACME", "55=ACMF", 55),
        ("59=0", "59=1", 59),
    ] {
        let problems = run(&FORWARD.replace(from, to));
        assert_eq!(rules(&problems), [format!("dma.terms_mismatch/{tag}")]);
    }
}

#[test]
fn private_text_holds_no_order_values() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", &FORWARD.replace("44=10.00", "44=77.31")),
    ]);
    let p = &problems[0];
    assert!(p.hits[0].observed.contains("77.31"));
    assert!(!p.public);
    for text in [&p.title, &p.what, &p.why, &p.fix, &p.expected] {
        assert!(!text.contains("77.31") && !text.contains("44=10"), "{text}");
    }
}

#[test]
fn an_order_with_no_forward_and_no_answer_is_a_drop() {
    assert_eq!(
        rules(&check(&[(0, "C>", NEW)])),
        ["dma.unforwarded_request/11"]
    );
    assert_eq!(
        rules(&check(&[(0, "V<", FORWARD)])),
        ["dma.unsolicited_venue_request/11"]
    );
    for reject in [
        exec("C1", "x1", "8", "8", 0, 0).as_str(),
        "35=j|45=2|372=D|380=0",
        "35=j|379=C1|372=D|380=0",
        "35=3|45=2|372=D|373=5",
    ] {
        let problems = check(&[(0, "C>", NEW), (5, "C<", reject)]);
        assert_eq!(rules(&problems), Vec::<String>::new(), "{reject}");
    }
    // A reject of another order does not answer this one.
    let other = check(&[(0, "C>", NEW), (5, "C<", "35=j|379=C9|372=D|380=0")]);
    assert!(rules(&other).contains(&"dma.unforwarded_request/11".to_owned()));
}

#[test]
fn a_retry_after_an_oms_reject_keeps_its_own_forward() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "C<", &exec("C1", "x1", "8", "8", 0, 0)),
        (10, "C>", &NEW.replace("C1", "C2").replace("34=2", "34=3")),
        (11, "V<", FORWARD),
        (
            12,
            "V>",
            &exec("V1", "e1", "2", "2", 100, 100).replace("150=2", "150=F"),
        ),
        (13, "C<", &exec("C2", "x2", "F", "2", 100, 100)),
    ]);
    assert_eq!(rules(&problems), Vec::<String>::new());
}

#[test]
fn a_session_resend_is_not_a_second_order_or_fill() {
    let fill = exec("C1", "x1", "F", "2", 100, 100) + "|34=2";
    let messages = [
        (0, "C>", NEW.to_owned()),
        (1, "C>", format!("{NEW}|43=Y")),
        (1, "V<", FORWARD.to_owned()),
        (2, "V>", exec("V1", "e1", "F", "2", 100, 100)),
        (3, "C<", fill.clone()),
        (4, "C<", format!("{fill}|43=Y")),
    ];
    let borrowed: Vec<_> = messages
        .iter()
        .map(|(t, l, m)| (*t, *l, m.as_str()))
        .collect();
    assert_eq!(rules(&check(&borrowed)), Vec::<String>::new());
    // Without PossDupFlag the same report is a duplicate execution.
    let mut repeated = borrowed.clone();
    repeated[5].2 = &fill;
    assert_eq!(rules(&check(&repeated)), ["dma.duplicate_relay/17"]);
}

#[test]
fn a_dropped_fill_does_not_shift_later_fills() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "V>", &exec("V1", "e1", "F", "1", 30, 30)),
        (3, "V>", &exec("V1", "e2", "F", "1", 50, 20)),
        (4, "C<", &exec("C1", "x2", "F", "1", 50, 20)),
    ]);
    assert_eq!(rules(&problems), ["dma.unrelayed_reply/11"]);
    assert_eq!(problems[0].hits.len(), 1);
}

#[test]
fn an_oms_can_answer_status_and_mass_cancel_requests() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "C>", "35=H|34=3|11=C1|55=ACME|54=1"),
        (3, "C<", &exec("C1", "0", "I", "0", 0, 0)),
        (4, "C>", "35=q|34=4|11=C2|530=1|55=ACME"),
        (5, "C<", "35=r|11=C2|530=1|531=1"),
        (6, "V<", "35=F|11=V2|41=V1|55=ACME|54=1|38=100"),
        (7, "V>", &(exec("V2", "e2", "4", "4", 0, 0) + "|41=V1")),
        (8, "C<", &exec("C1", "x2", "4", "4", 0, 0)),
    ]);
    assert_eq!(rules(&problems), Vec::<String>::new());
}

#[test]
fn an_order_older_than_the_window_still_pairs() {
    let problems = check(&[
        (0, "V>", &exec("V1", "e1", "F", "1", 30, 30)),
        (1, "C<", &exec("C1", "x1", "F", "1", 30, 30)),
        (2, "C>", "35=F|34=3|11=C2|41=C1|55=ACME|54=1|38=100"),
        (3, "V<", "35=F|34=3|11=V2|41=V1|55=ACME|54=1|38=100"),
        (4, "V>", &(exec("V2", "e2", "4", "4", 30, 0) + "|41=V1")),
        (5, "C<", &(exec("C2", "x2", "4", "4", 30, 0) + "|41=C1")),
    ]);
    assert_eq!(rules(&problems), Vec::<String>::new());
}

#[test]
fn a_dropped_cancel_never_takes_another_orders_cancel() {
    let second = |text: &str| text.replace("C1", "C2").replace("V1", "V2");
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "C>", &second(NEW)),
        (3, "V<", &second(FORWARD)),
        (4, "C>", "35=F|34=4|11=C3|41=C1|55=ACME|54=1|38=100"),
        (5, "C>", "35=F|34=5|11=C4|41=C2|55=ACME|54=1|38=100"),
        (6, "V<", "35=F|34=4|11=V4|41=V2|55=ACME|54=1|38=100"),
    ]);
    assert_eq!(rules(&problems), ["dma.unforwarded_request/11"]);
    assert!(problems[0].hits[0].observed.contains("C3"));
}

#[test]
fn a_business_reject_can_become_an_order_reject() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "V>", "35=j|45=2|379=V1|372=D|380=0"),
        (3, "C<", &exec("C1", "x1", "8", "8", 0, 0)),
    ]);
    assert_eq!(rules(&problems), Vec::<String>::new());
}

#[test]
fn an_oms_can_report_new_before_a_fill_and_query_its_own_order() {
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "V<", "35=H|11=V1|55=ACME|54=1"),
        (3, "V>", &exec("V1", "e0", "I", "0", 0, 0)),
        (3, "V>", &exec("V1", "e1", "F", "2", 100, 100)),
        (4, "C<", &exec("C1", "x0", "0", "0", 0, 0)),
        (5, "C<", &exec("C1", "x1", "F", "2", 100, 100)),
    ]);
    assert_eq!(rules(&problems), ["dma.local_new/150"]);
    assert_eq!(problems[0].severity, Severity::Note);
}

#[test]
fn an_oms_can_reject_a_cancel_of_a_filled_order_before_the_venue_does() {
    let run = |status: &str| {
        check(&[
            (0, "C>", NEW),
            (1, "V<", FORWARD),
            (2, "C>", "35=F|34=3|11=C2|41=C1|55=ACME|54=1|38=100"),
            (3, "V<", "35=F|34=3|11=V2|41=V1|55=ACME|54=1|38=100"),
            (4, "V>", &exec("V1", "e1", "F", "6", 100, 100)),
            (5, "C<", &format!("35=9|11=C2|41=C1|39={status}|434=1")),
            (6, "C<", &exec("C1", "x1", "F", "2", 100, 100)),
            (7, "V>", "35=9|11=V2|41=V1|39=2|434=1"),
        ])
    };
    assert_eq!(rules(&run("2")), Vec::<String>::new());
    assert_eq!(rules(&run("0")), ["dma.state_mismatch/39"]);
}

#[test]
fn a_status_report_that_no_query_asked_for_must_be_relayed() {
    let answer = exec("V1", "e0", "I", "0", 0, 0);
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "V<", "35=H|11=V1|55=ACME|54=1"),
        (3, "V>", &answer),
        (4, "V>", &answer.replace("e0", "e1")),
    ]);
    assert_eq!(rules(&problems), ["dma.unrelayed_reply/11"]);
    assert_eq!(problems[0].hits.len(), 1);
}

#[test]
fn a_report_with_a_wrong_side_symbol_or_reject_reference_is_named() {
    for (from, to, tag) in [("54=1", "54=2", 54), ("55=ACME", "55=ACMF", 55)] {
        let relayed = exec("C1", "x1", "F", "2", 100, 100).replace(from, to);
        let problems = check(&[
            (0, "C>", NEW),
            (1, "V<", FORWARD),
            (2, "V>", &exec("V1", "e1", "F", "2", 100, 100)),
            (3, "C<", &relayed),
        ]);
        assert_eq!(rules(&problems), [format!("dma.state_mismatch/{tag}")]);
    }
    let problems = check(&[
        (0, "C>", NEW),
        (1, "V<", FORWARD),
        (2, "V>", "35=j|45=2|379=V1|372=D|380=0"),
        (3, "C<", "35=j|45=2|379=C9|372=D|380=0"),
    ]);
    assert_eq!(rules(&problems), ["dma.clordid_chain/379"]);
}

#[test]
fn an_altered_order_that_the_venue_rejects_is_still_an_altered_order() {
    for (from, to, tag) in [("38=100", "38=10", 38), ("55=ACME", "55=ACMF", 55)] {
        let alter = |text: &str| text.replace(from, to);
        let problems = check(&[
            (0, "C>", NEW),
            (1, "V<", &alter(FORWARD)),
            (2, "V>", &exec("V1", "e1", "8", "8", 0, 0)),
            (3, "C<", &exec("C1", "x1", "8", "8", 0, 0)),
        ]);
        assert_eq!(rules(&problems), [format!("dma.terms_mismatch/{tag}")]);
    }
}

#[test]
fn terms_that_the_oms_adds_are_named() {
    let run = |new: &str, forward: &str| rules(&check(&[(0, "C>", new), (1, "V<", forward)]));
    let day = NEW.replace("|59=0", "");
    assert_eq!(run(&day, FORWARD), Vec::<String>::new());
    let gtc = FORWARD.replace("59=0", "59=1");
    assert_eq!(run(&day, &gtc), ["dma.terms_mismatch/59"]);
    let stop = format!("{FORWARD}|99=9");
    assert_eq!(run(NEW, &stop), ["dma.terms_mismatch/99"]);
}

#[test]
fn a_mass_cancel_excuses_only_later_cancels_in_its_scope() {
    let run = |symbol: &str, cancel_at: u64, target: &str| {
        let mass = format!("35=q|34=4|11=C2|530=1|55={symbol}");
        let cancel = format!("35=F|11=V2|41={target}|55=ACME|54=1|38=100");
        let mut messages = vec![
            (0, "C>", NEW),
            (1, "V<", FORWARD),
            (4, "C>", mass.as_str()),
            (5, "C<", "35=r|11=C2|530=1|531=1"),
            (cancel_at, "V<", cancel.as_str()),
        ];
        messages.sort_by_key(|m| m.0);
        rules(&check(&messages))
    };
    assert_eq!(run("ACME", 6, "V1"), Vec::<String>::new());
    for (symbol, at, target) in [("ACME", 3, "V1"), ("OTHER", 6, "V1"), ("ACME", 6, "V9")] {
        assert_eq!(
            run(symbol, at, target),
            ["dma.unsolicited_venue_request/11"],
            "{symbol} {at} {target}"
        );
    }
}

#[test]
fn a_message_whose_other_half_can_lie_before_the_cut_is_not_a_fault() {
    let fill = exec("C1", "x1", "F", "2", 100, 100);
    let late = u64::try_from(CUT_MARGIN_MS).unwrap() + 1;
    let severities = |at: u64, cut: Option<i64>| -> Vec<Severity> {
        check_cut(&[(at, "V<", FORWARD), (at, "C<", &fill)], cut)
            .iter()
            .map(|p| p.severity)
            .collect()
    };
    assert_eq!(severities(1, Some(0)), [Severity::CouldNotCheck; 2]);
    assert_eq!(severities(1, None), [Severity::MustFix; 2]);
    assert_eq!(severities(late, Some(0)), [Severity::MustFix; 2]);
    // A request that the client sent after the cut has no excuse.
    let dropped = check_cut(&[(1, "C>", NEW)], Some(0));
    assert_eq!(dropped[0].severity, Severity::MustFix);
}
