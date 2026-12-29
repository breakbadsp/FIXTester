mod peer;

use super::run::{Act, Seqs, parse};
use super::*;
use peer::{Action, Peer, Quirk, Sent};

/// 2026-12-27 10:00:00 UTC, the clock of the simulated peer.
const UTC_MS: u64 = 1_798_365_600_000;
const UTC_MINUTES: u64 = 27 * 1440 + 600;
const STEP_MS: u64 = 10;

fn options(side: Side, version: Version) -> Options {
    Options {
        side,
        version,
        sender: "TESTER".into(),
        target: "PEER".into(),
        heartbeat: 1,
        reply_ms: 1000,
        first_seq: 1,
        credentials: (side == Side::Client && version != Version::Fix42)
            .then(|| ("user".into(), Secret("s3cret".into()))),
        utc_ms: UTC_MS,
    }
}

fn peer_for(options: &Options) -> Peer {
    let mut peer = Peer::new(options.side, options.version.begin_string());
    peer.password = options.credentials.as_ref().map(|(_, p)| p.0.clone());
    peer
}

struct Played {
    verdict: judge::Verdict,
    seqs: Seqs,
    /// The events of the peer until the verdict, and whether the last one was a disconnect.
    decided_at: usize,
    closed_last: bool,
    sent: Vec<Vec<u8>>,
}

/// Plays one scenario against the simulated peer in virtual time.
fn play(options: &Options, scenario: Scenario, seqs: Seqs, peer: &mut Peer) -> Played {
    let mut run = Run::new(options, scenario, seqs);
    let mut now = 0;
    let mut open = false;
    let mut sent = Vec::new();
    let mut decided_at = None;
    let mut closed_last = false;
    let mut delivered = 0;
    loop {
        now += STEP_MS;
        assert!(now < 120_000, "{scenario:?} does not end");
        if open {
            peer.tick(now);
        }
        for event in peer.take() {
            if !open {
                continue;
            }
            delivered += 1;
            closed_last = matches!(event, Sent::Close);
            match event {
                Sent::Message(bytes) => {
                    run.received(now, &parse(options.version.into(), &bytes).unwrap());
                }
                Sent::Close => {
                    open = false;
                    run.closed(now);
                }
            }
            if decided_at.is_none() && run.decided() {
                decided_at = Some((delivered, closed_last));
            }
        }
        for act in run.poll(now) {
            match act {
                Act::Send { chunks, frames } => {
                    assert_eq!(chunks.concat(), frames.concat());
                    sent.extend(frames);
                    if open {
                        peer.feed(now, &chunks);
                    }
                }
                Act::Close => {
                    open = false;
                    peer.disconnected();
                }
            }
        }
        if run.done() {
            break;
        }
        if run.wants_connection() && !open {
            if peer.connect(now) {
                open = true;
                run.connected(now);
            } else {
                run.no_connection("The peer did not connect.");
            }
        }
    }
    let (decided_at, closed_last) = decided_at.unwrap_or((delivered, closed_last));
    Played {
        seqs: run.seqs(),
        verdict: run.verdict(),
        decided_at,
        closed_last,
        sent,
    }
}

const FIRST: Seqs = Seqs { out: 1, peer: 1 };

fn every(mut check: impl FnMut(&Options, Scenario)) {
    for side in [Side::Client, Side::Venue] {
        for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
            let options = options(side, version);
            for scenario in Scenario::ALL {
                if scenario.spec().runs_on(side) && scenario.skipped(&options).is_none() {
                    check(&options, scenario);
                }
            }
        }
    }
}

fn verdict_of(
    options: &Options,
    scenario: Scenario,
    action: Action,
    quirk: Quirk,
) -> judge::Verdict {
    let mut peer = peer_for(options);
    peer.action = action;
    peer.quirk = quirk;
    play(options, scenario, FIRST, &mut peer).verdict
}

#[test]
fn a_peer_that_follows_fix_passes_every_scenario_in_one_run() {
    for side in [Side::Client, Side::Venue] {
        for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
            let options = options(side, version);
            let mut peer = peer_for(&options);
            let mut seqs = FIRST;
            for scenario in Scenario::ALL {
                if !scenario.spec().runs_on(side) || scenario.skipped(&options).is_some() {
                    continue;
                }
                let played = play(&options, scenario, seqs, &mut peer);
                seqs = played.seqs;
                assert_eq!(
                    played.verdict.outcome,
                    Outcome::Pass,
                    "{side:?} {version:?} {scenario:?} {:?}",
                    played.verdict
                );
                assert_ne!(played.verdict.reaction, "");
            }
        }
    }
}

/// The scenarios whose fault the peer finds itself, and the actions that FIX allows besides
/// `Right`. Written from the FIX session test cases, not from the scenario table.
fn allowed(scenario: Scenario, version: Version) -> Option<Vec<Action>> {
    use Action::{
        Close, Ignore, Logout, Process, RejectBare, RejectEnd, RejectOnly, RejectWrong, Unsupported,
    };
    Some(match scenario {
        Scenario::LogonWrongCompId
        | Scenario::LogonWrongCredentials
        | Scenario::LogonMissingCredentials
        | Scenario::LogonBadHeartbeat
        | Scenario::LogonNotFirst
        | Scenario::LogonSeqTooLow
        | Scenario::SeqTooLow
        | Scenario::WrongBeginString => vec![RejectEnd, Logout, Close],
        Scenario::StaleSendingTime | Scenario::WrongCompId => vec![RejectEnd],
        Scenario::PossDupDuplicate => vec![Ignore],
        Scenario::SecondLogon => vec![
            Ignore,
            Process,
            RejectBare,
            RejectOnly,
            RejectWrong,
            RejectEnd,
            Logout,
            Close,
        ],
        Scenario::PossDupLateOrigTime => vec![RejectBare, RejectOnly, RejectEnd],
        // FIX gives no reason code for a GapFill backwards.
        Scenario::GapFillBackwards => vec![RejectBare, RejectOnly, RejectWrong],
        Scenario::DuplicateTag | Scenario::WrongGroupCount if version == Version::Fix42 => {
            vec![RejectBare, RejectOnly, RejectWrong]
        }
        Scenario::UnknownMsgType => vec![RejectBare, RejectOnly, Unsupported],
        Scenario::ResetBackwards
        | Scenario::PossDupNoOrigTime
        | Scenario::MissingRequired
        | Scenario::DuplicateTag
        | Scenario::EmptyValue
        | Scenario::WrongType
        | Scenario::InvalidEnum
        | Scenario::WrongGroupCount
        | Scenario::UnknownTag => vec![RejectBare, RejectOnly],
        _ => return None,
    })
}

#[test]
fn each_wrong_reaction_fails_and_each_allowed_reaction_passes() {
    let mut checked = 0;
    every(|options, scenario| {
        let Some(allowed) = allowed(scenario, options.version) else {
            return;
        };
        for action in Action::ALL {
            let expected = if action == Action::Right || allowed.contains(&action) {
                Outcome::Pass
            } else if scenario == Scenario::WrongGroupCount && action == Action::Unsupported {
                Outcome::Inconclusive
            } else {
                Outcome::Fail
            };
            let verdict = verdict_of(options, scenario, action, Quirk::None);
            assert_eq!(
                verdict.outcome, expected,
                "{:?} {:?} {scenario:?} {action:?} {verdict:?}",
                options.side, options.version
            );
            checked += 1;
        }
    });
    assert!(checked > 1000, "{checked}");
}

#[test]
fn garbled_frames_are_ignored_not_counted_answered_or_punished() {
    every(|options, scenario| {
        if !matches!(scenario, Scenario::BadChecksum | Scenario::BadBodyLength) {
            return;
        }
        for action in [
            Action::Ignore,
            Action::RejectOnly,
            Action::Logout,
            Action::Close,
            Action::Hang,
        ] {
            let verdict = verdict_of(options, scenario, action, Quirk::None);
            assert_eq!(
                verdict.outcome,
                Outcome::Fail,
                "{scenario:?} {action:?} {verdict:?}"
            );
        }
        let verdict = verdict_of(options, scenario, Action::Right, Quirk::AnswersGarbled);
        assert_eq!(verdict.outcome, Outcome::Fail, "{scenario:?} {verdict:?}");
    });
}

#[test]
#[allow(clippy::too_many_lines)] // A table.
fn wrong_reactions_to_valid_messages_fail() {
    use Outcome::{Fail, Inconclusive, Pass};
    let resend = [Scenario::ResendFinite, Scenario::ResendToInfinity];
    let gaps = [
        Scenario::SequenceGap,
        Scenario::BadChecksum,
        Scenario::BadBodyLength,
        Scenario::LogonSeqTooHigh,
    ];
    let skips = [Scenario::GapFill, Scenario::SequenceReset];
    let one = |s: Scenario| vec![s];
    for (quirk, scenarios, expected) in [
        (Quirk::DropsSplit, one(Scenario::SplitFrames), Fail),
        (
            Quirk::AnswersFirstOnly,
            one(Scenario::CoalescedFrames),
            Fail,
        ),
        (Quirk::AnswersReversed, one(Scenario::CoalescedFrames), Fail),
        (Quirk::DiesOnGarbage, one(Scenario::GarbageBytes), Fail),
        (Quirk::NoReconnect, one(Scenario::Disconnect), Inconclusive),
        (Quirk::ReusesSequence, one(Scenario::Disconnect), Fail),
        (Quirk::ResetsOnLogon, one(Scenario::Disconnect), Pass),
        (Quirk::NeverTestRequests, one(Scenario::Silence), Fail),
        (Quirk::NeverDropsSilent, one(Scenario::Silence), Fail),
        (Quirk::DropsWithoutTestRequest, one(Scenario::Silence), Fail),
        (Quirk::ClosesOnLogout, one(Scenario::Logout), Fail),
        (Quirk::IgnoresLogout, one(Scenario::Logout), Fail),
        (Quirk::UsesRefusedSession, one(Scenario::LogonRefused), Fail),
        (
            Quirk::WaitsAfterRefusal,
            one(Scenario::LogonRefused),
            Inconclusive,
        ),
        (Quirk::RefusesReset, one(Scenario::LogonReset), Pass),
        (Quirk::IgnoresReset, one(Scenario::LogonReset), Fail),
        (Quirk::IgnoresGap, gaps.to_vec(), Fail),
        (Quirk::AsksFromOne, gaps.to_vec(), Fail),
        (Quirk::AsksAfterSkip, skips.to_vec(), Fail),
        (Quirk::ResendIgnored, resend.to_vec(), Fail),
        (Quirk::ResendRejected, resend.to_vec(), Fail),
        (Quirk::LogsOutOnResend, resend.to_vec(), Fail),
        (Quirk::ResendsAdmin, resend.to_vec(), Fail),
        (Quirk::ResendWithReset, resend.to_vec(), Fail),
        (Quirk::ResendStartsLate, resend.to_vec(), Fail),
        (Quirk::ResendStopsEarly, resend.to_vec(), Fail),
        (Quirk::ResendPastOwn, resend.to_vec(), Fail),
        (Quirk::ResendWithoutPossDup, resend.to_vec(), Fail),
        (Quirk::ResendWithoutOrigTime, resend.to_vec(), Fail),
        (Quirk::ResendToNext, resend.to_vec(), Pass),
    ] {
        every(|options, scenario| {
            if !scenarios.contains(&scenario) {
                return;
            }
            let verdict = verdict_of(options, scenario, Action::Right, quirk);
            assert_eq!(
                verdict.outcome, expected,
                "{:?} {scenario:?} {quirk:?} {verdict:?}",
                options.side
            );
        });
    }
    // Only an acceptor confirms a reset with its Logon.
    let client = options(Side::Client, Version::Fix44);
    let verdict = verdict_of(
        &client,
        Scenario::LogonReset,
        Action::Right,
        Quirk::ResetWithoutFlag,
    );
    assert_eq!(verdict.outcome, Fail, "{verdict:?}");
    let verdict = verdict_of(
        &client,
        Scenario::SequenceGap,
        Action::Right,
        Quirk::AsksForever,
    );
    assert_eq!(verdict.outcome, Fail, "{verdict:?}");
}

/// Cuts the evidence of a correct peer after each event. Nothing but the full evidence passes.
#[test]
fn missing_evidence_never_passes() {
    let mut cuts = 0;
    every(|options, scenario| {
        let full = play(options, scenario, FIRST, &mut peer_for(options));
        assert_eq!(full.verdict.outcome, Outcome::Pass, "{scenario:?}");
        for kept in 0..full.decided_at {
            // A Logout alone proves the end of the session.
            if full.closed_last && kept + 1 == full.decided_at {
                continue;
            }
            let mut peer = peer_for(options);
            peer.mute_after = kept;
            let cut = play(options, scenario, FIRST, &mut peer).verdict;
            assert_ne!(
                cut.outcome,
                Outcome::Pass,
                "{:?} {scenario:?} after {kept} of {}: {cut:?}",
                options.side,
                full.decided_at
            );
            cuts += 1;
        }
    });
    assert!(cuts > 500, "{cuts}");
}

/// A peer that never had a clean session reacts to everything with a Logout or a disconnect.
/// That must not look like the right reaction to a fault.
#[test]
fn a_peer_that_refuses_a_clean_session_is_inconclusive() {
    every(|options, scenario| {
        let mut peer = peer_for(options);
        peer.password = Some("another".into());
        let verdict = play(options, scenario, FIRST, &mut peer).verdict;
        assert_eq!(
            verdict.outcome,
            Outcome::Inconclusive,
            "{:?} {scenario:?} {verdict:?}",
            options.side
        );
    });
}

#[test]
fn a_peer_with_other_sequence_numbers_is_matched_before_the_fault() {
    every(|options, scenario| {
        // The peer expects a higher number: it names it in a Logout.
        let mut peer = peer_for(options);
        peer.expected = 50;
        peer.out = 70;
        let low = play(options, scenario, FIRST, &mut peer).verdict;
        assert_eq!(low.outcome, Outcome::Pass, "{scenario:?} {low:?}");
        assert!(low.notes[0].contains("expected MsgSeqNum 50"), "{low:?}");
        // The peer expects a lower number: it asks for the gap.
        let high = play(
            options,
            scenario,
            Seqs { out: 90, peer: 1 },
            &mut peer_for(options),
        );
        assert_eq!(high.verdict.outcome, Outcome::Pass, "{scenario:?}");
    });
}

#[test]
fn a_peer_that_resets_on_each_logon_gets_no_invalid_logon_reply() {
    every(|options, scenario| {
        if options.side == Side::Client {
            return;
        }
        let verdict = verdict_of(options, scenario, Action::Right, Quirk::ResetsOnLogon);
        let expected = match scenario {
            Scenario::LogonSeqTooLow | Scenario::LogonSeqTooHigh => Outcome::Inconclusive,
            _ => Outcome::Pass,
        };
        assert_eq!(verdict.outcome, expected, "{scenario:?} {verdict:?}");
    });
}

#[test]
fn a_credential_with_separator_characters_stays_hidden() {
    let mut options = options(Side::Client, Version::Fix44);
    for password in ["ab|SECRET", r"ab\x01SECRET", "ab=SECRET", "|554=x|SECRET"] {
        options.credentials = Some(("de|SECRET".into(), Secret(password.into())));
        let logon = &Run::sample(&options, Scenario::LogonSeqTooHigh)[0];
        assert!(String::from_utf8_lossy(logon).contains(password));
        let text = masked(logon);
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("|553=••••|554=••••|10="), "{text}");
    }
    assert_eq!(masked(b"\0\xffno|t FIX"), r"\x00\xFFno|t FIX");
}

#[test]
fn the_suite_sends_no_orders_and_never_shows_the_password() {
    every(|options, scenario| {
        let played = play(options, scenario, FIRST, &mut peer_for(options));
        for frame in played.sent.iter().chain(&Run::sample(options, scenario)) {
            let text = masked(frame);
            assert!(!text.contains("s3cret"), "{text}");
            let kind = text.split("|35=").nth(1).and_then(|t| t.split('|').next());
            assert!(
                matches!(
                    kind,
                    None | Some("0" | "1" | "2" | "4" | "5" | "A" | "B" | "ZZ")
                ),
                "{scenario:?} {text}"
            );
        }
    });
    let config: Config = serde_json::from_str(
        r#"{"profile":1,"reply_ms":1,"connect_ms":1000,"first_seq":1,"username":"u","password":"s3cret"}"#,
    )
    .unwrap();
    assert_eq!(config.password.0, "s3cret");
    assert!(!format!("{config:?}").contains("s3cret"));
}

/// A data field of the venue can hold the separator.
#[test]
fn a_peer_message_is_read_with_the_length_fields_of_the_dictionary() {
    use crate::dialect::SessionDictionary;
    use crate::dialect::tests::{VENUE, frame};
    let xml = VENUE.replace(
        "  </fields>",
        "    <field number=\"5000\" name=\"SealLen\" type=\"LENGTH\"/>\n    \
         <field number=\"5001\" name=\"Seal\" type=\"DATA\"/>\n  </fields>",
    );
    let venue = SessionDictionary::load(Version::Fix44, "seal.xml", &xml).unwrap();
    let bytes = frame("35=0|49=A|56=B|34=2|52=20260102-05:30:00.000|5000=3|5001=a\u{1}b");
    let message = parse(venue.dialect(), &bytes).unwrap();
    assert_eq!(message.get(5001), Some("a\u{1}b"));
    assert!(parse(Version::Fix44.into(), &bytes).is_none());
    // The fallback still reads what the codec refuses.
    let empty = frame("35=0|49=A|56=B|34=2|52=20260102-05:30:00.000|112=");
    assert_eq!(parse(venue.dialect(), &empty).unwrap().get(112), Some(""));
}

#[test]
fn every_scenario_has_a_side_a_rule_and_a_preview() {
    let mut names = std::collections::BTreeSet::new();
    for spec in Scenario::catalogue() {
        assert!(spec.client || spec.venue, "{:?}", spec.scenario);
        assert!(names.insert(spec.title), "{}", spec.title);
        for text in [spec.reference, spec.given, spec.expect] {
            assert_ne!(text, "");
        }
    }
    every(|options, scenario| {
        let silent = matches!(scenario, Scenario::Silence | Scenario::Disconnect);
        assert_eq!(
            Run::sample(options, scenario).is_empty(),
            silent,
            "{scenario:?}"
        );
    });
}
