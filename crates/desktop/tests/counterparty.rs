#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use fixreagent::{Flow, Outcome, Policy, Profile, RecordedMessage, Recording, Scenario, Version};
use fixtester_desktop::counterparty::{
    Direction, Problem, Severity, Source, View, analyze, import,
};

fn frame(fields: &str) -> Vec<u8> {
    let body = fields.replace('|', "\x01");
    let raw = format!("8=FIX.4.4\x019={}\x01{body}", body.len());
    let sum = raw.bytes().fold(0u8, u8::wrapping_add);
    format!("{raw}10={sum:03}\x01").into_bytes()
}

fn ping() -> Recording {
    let profile = Profile::standard(Version::Fix44);
    let mut log = Recording::new(&profile, Policy::default(), 0, vec![]);
    for (at, flow, body) in [
        (
            0,
            Flow::Sent,
            "35=1|49=CLIENT|56=BROKER|34=1|52=20261213-10:00:00|112=PING-47|",
        ),
        (
            380,
            Flow::Received,
            "35=0|49=BROKER|56=CLIENT|34=1|52=20261213-10:00:00|112=PING-48|",
        ),
    ] {
        log.push_message(at, RecordedMessage::wire(flow, frame(body)))
            .unwrap();
    }
    log.header.end_ms = 2000;
    log
}

#[test]
fn replay_links_the_request_and_shows_the_unmatched_heartbeat_as_context() {
    let mut log = ping();
    let mut data = vec![];
    log.write(&mut data).unwrap();
    let imported = import(&data, Version::Fix42).unwrap();
    assert_eq!(log, imported);
    let report = analyze(imported, Source::Import).unwrap();
    assert_eq!(report.cases.len(), 16);
    let case = report
        .cases
        .iter()
        .find(|c| c.spec.scenario == Scenario::TestRequest)
        .unwrap();
    assert_eq!(case.outcome, Outcome::Fail);
    assert_eq!(case.evidence[0].events[0].0, 1);
    let detail = report.inspect(2, Some(1), View::Private).unwrap();
    assert!(
        detail
            .fields
            .iter()
            .any(|f| f.tag == 112 && f.value == "PING-48")
    );
    assert!(detail.diff.iter().any(|d| d.tag == Some(112)));
    log.push_message(
        2000,
        RecordedMessage::wire(
            Flow::Received,
            frame("35=0|49=BROKER|56=CLIENT|34=2|52=20261213-10:00:02|112=PING-47|"),
        ),
    )
    .unwrap();
    let report = analyze(log, Source::Import).unwrap();
    assert!(
        report
            .cases
            .iter()
            .any(|c| c.spec.scenario == Scenario::TestRequest && c.outcome == Outcome::Pass)
    );
}

use fixtester_desktop::{
    counterparty::Command,
    engine::{Engine, ProfileInput},
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

fn wait(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(6), "worker timeout");
        thread::sleep(Duration::from_millis(10));
    }
}
fn receive(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    while fix_codec::frame(&out, 16384).unwrap().is_none() {
        let mut b = [0];
        stream.read_exact(&mut b).unwrap();
        out.push(b[0]);
    }
    out
}

#[test]
fn preview_is_offline_and_active_test_is_exclusive_and_replayable() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("tests.db")).unwrap();
    let lab = engine.counterparty_lab();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let profile = test_profile(&engine, &listener);
    verify_previews(&engine, profile);
    let scenario = Scenario::TestRequest;
    let preview = engine.preview_test(profile, scenario, 500).unwrap();
    assert!(
        engine
            .counterparty(Command::Run {
                profile,
                scenario: Scenario::Reset,
                target: preview.target.clone(),
                reply_ms: 500
            })
            .is_err()
    );
    assert!(listener.accept().is_err());
    engine
        .counterparty(Command::Run {
            profile,
            scenario,
            target: preview.target,
            reply_ms: 500,
        })
        .unwrap();
    wait(|| lab.status().message.contains("Waiting") || !lab.status().busy);
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(engine.start_session(profile, false).is_err());
    assert!(engine.clean_start_session(profile).is_err());
    assert!(engine.delete_profile(profile).is_err());
    assert!(receive(&mut stream).windows(4).any(|w| w == b"35=A"));
    stream
        .write_all(&frame(
            "35=A|49=BROKER|56=CLIENT|34=1|52=20261213-10:00:00|98=0|108=30|",
        ))
        .unwrap();
    assert!(receive(&mut stream).windows(4).any(|w| w == b"35=1"));
    stream
        .write_all(&frame(
            "35=0|49=BROKER|56=CLIENT|34=2|52=20261213-10:00:00|112=WRONG|",
        ))
        .unwrap();
    wait(|| !lab.status().busy);
    let generation = lab.status().generation;
    let report = lab.report().unwrap();
    assert!(
        report
            .cases
            .iter()
            .any(|c| c.spec.scenario == scenario && c.outcome == Outcome::Fail),
        "{:?}",
        lab.status()
    );
    assert_eq!(report.rows.len(), 4);
    let bytes = lab.save(generation).unwrap();
    engine
        .counterparty(replay_command(generation, None))
        .unwrap();
    wait(|| !lab.status().busy);
    assert!(lab.save(generation).is_err());
    assert_eq!(lab.save(lab.status().generation).unwrap(), bytes);
    assert!(listener.accept().is_err());
    let session = &engine.profiles().unwrap()[0];
    assert_eq!((session.next_sender, session.next_target), (1, 1));
}

#[test]
fn observation_captures_real_writes_and_leaves_workstation_running() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("observe.db")).unwrap();
    let pair = engine.create_loopback_pair().unwrap();
    let profile = pair.initiator_id;
    engine.start_session(pair.acceptor_id, false).unwrap();
    wait(|| {
        engine
            .profiles()
            .unwrap()
            .iter()
            .any(|p| p.phase == "Listening")
    });
    engine.start_session(profile, false).unwrap();
    wait(|| {
        engine
            .profiles()
            .unwrap()
            .iter()
            .any(|p| p.id == profile && p.active)
    });
    let lab = engine.counterparty_lab();
    engine.counterparty(Command::Observe { profile }).unwrap();
    wait(|| lab.status().message.starts_with("Observing"));
    engine.send_test_request(profile).unwrap();
    wait(|| {
        lab.report().is_some_and(|r| {
            r.cases
                .iter()
                .any(|c| c.spec.scenario == Scenario::TestRequest && c.outcome == Outcome::Pass)
        })
    });
    engine.counterparty(Command::Stop).unwrap();
    wait(|| !lab.status().busy);
    let live = lab.report().unwrap();
    assert!(live.rows.iter().any(|r| r.flow == "Sent" && r.kind == "1"));
    let before = engine.profiles().unwrap();
    engine
        .counterparty(Command::History {
            profile,
            focus: None,
        })
        .unwrap();
    wait(|| !lab.status().busy);
    let r = lab.report().unwrap();
    assert!(r.rows.iter().any(|r| r.kind == "0"));
    assert!(
        !r.cases
            .iter()
            .any(|c| c.spec.scenario == Scenario::PeerLogon && c.outcome == Outcome::Pass)
    );
    assert!(
        !r.cases
            .iter()
            .any(|c| c.spec.scenario == Scenario::TestRequest && c.outcome == Outcome::Fail)
    );
    let after = engine.profiles().unwrap();
    for (a, b) in before.iter().zip(&after) {
        assert!(b.active);
        assert_eq!(
            (a.next_sender, a.next_target),
            (b.next_sender, b.next_target)
        );
    }
    engine.shutdown();
}

#[test]
fn untrusted_logs_stay_diagnostic_and_masked() {
    let log = import(b"35=D|54=Z|554=private-test|\n", Version::Fix44).unwrap();
    let r = analyze(log, Source::Import).unwrap();
    assert!(r.cases.iter().all(|c| c.outcome == Outcome::Skipped));
    assert!(!serde_json::to_string(&r).unwrap().contains("private-test"));
    assert!(
        !r.inspect(1, None, View::Full)
            .unwrap()
            .raw
            .contains("private-test")
    );
    assert!(
        r.inspect(1, None, View::Original)
            .unwrap()
            .raw
            .contains("private-test")
    );
    assert!(import(b"not a log", Version::Fix44).is_err());
    let mut log = ping();
    log.events[0].elapsed_ms = 501;
    assert!(analyze(log, Source::Import).is_err());
}

fn sent(bodies: &[String]) -> Recording {
    let profile = Profile::standard(Version::Fix44);
    let mut log = Recording::new(&profile, Policy::default(), 0, vec![]);
    for (i, body) in bodies.iter().enumerate() {
        let bytes = if let Some(b) = body.strip_prefix("BADSUM|") {
            let mut f = frame(b);
            let n = f.len();
            let sum = if &f[n - 4..n - 1] == b"001" {
                b"002"
            } else {
                b"001"
            };
            f[n - 4..n - 1].copy_from_slice(sum);
            f
        } else {
            frame(body)
        };
        log.push_message(i as u64 * 100, RecordedMessage::wire(Flow::Sent, bytes))
            .unwrap();
    }
    log.header.end_ms = 2000;
    log
}

fn heartbeat(seq: u32) -> String {
    format!("35=0|49=CLIENT|56=BROKER|34={seq}|52=20261213-10:00:00|100=XLON|")
}

#[test]
fn repeated_problem_is_one_card_that_lists_every_message() {
    let r = analyze(
        sent(&[heartbeat(1), heartbeat(2), heartbeat(3)]),
        Source::Import,
    )
    .unwrap();
    let p = r
        .problems
        .iter()
        .find(|p| p.rule == "field.disallowed")
        .unwrap();
    assert_eq!(
        p.title,
        "ExDestination (100) is not allowed in Heartbeat (35=0)"
    );
    assert_eq!(
        (p.severity, p.direction, p.tag),
        (Severity::MustFix, Direction::Sent, Some(100))
    );
    let heartbeats: Vec<u64> = r
        .rows
        .iter()
        .filter(|e| e.kind == "0")
        .map(|e| e.id)
        .collect();
    assert_eq!(p.hits.iter().map(|h| h.id).collect::<Vec<_>>(), heartbeats);
    assert!(p.hits.iter().all(|h| h.observed == "XLON"), "{:?}", p.hits);
    assert_eq!(
        (p.kind.as_str(), p.message.as_str()),
        ("0", "Heartbeat (35=0)")
    );
    assert!(!p.public);
    assert!(
        [&p.what, &p.why, &p.fix]
            .iter()
            .all(|t| !t.is_empty() && !t.contains('{'))
    );
}

#[test]
fn framing_problems_come_first_then_larger_problems() {
    let bad = format!("BADSUM|{}", heartbeat(4));
    let r = analyze(
        sent(&[heartbeat(1), heartbeat(2), heartbeat(3), bad]),
        Source::Import,
    )
    .unwrap();
    let first = &r.problems[0];
    assert_eq!(
        (first.rule.as_str(), first.fix_first),
        ("frame.checksum", true)
    );
    assert_eq!(r.summary.level, Some(Severity::MustFix));
    assert!(r.summary.fix_first);
    assert!(
        r.summary.headline.starts_with("Not conformant · "),
        "{:?}",
        r.summary
    );
    assert!(
        r.summary.detail.starts_with("4 of 4 messages affected · "),
        "{:?}",
        r.summary
    );
    let key = |p: &Problem| (p.severity, !p.fix_first, std::cmp::Reverse(p.hits.len()));
    assert!(
        r.problems.windows(2).all(|w| key(&w[0]) <= key(&w[1])),
        "{:?}",
        r.problems
    );
}

#[test]
fn rows_carry_direction_and_a_readable_time() {
    let mut log = ping();
    if let fixreagent::EventKind::Message(m) = &mut log.events[0].kind {
        m.utc_ms = Some(1_797_588_000_123);
    }
    let r = analyze(log, Source::Import).unwrap();
    let rows: Vec<_> = r
        .rows
        .iter()
        .map(|e| (e.direction, e.time.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            (Direction::Sent, "10:00:00.123"),
            (Direction::Received, "+380 ms")
        ]
    );
}

#[test]
fn inspector_shows_values_unless_private_and_credentials_only_in_original() {
    let r = analyze(
        import(b"35=A|100=XLON|554=private-test|\n", Version::Fix44).unwrap(),
        Source::Import,
    )
    .unwrap();
    let value = |view, tag| {
        let d = r.inspect(1, None, view).unwrap();
        (
            d.fields.into_iter().find(|f| f.tag == tag).unwrap().value,
            d.raw,
        )
    };
    let (exdest, raw) = value(View::Full, 100);
    assert_eq!(exdest, "XLON");
    assert_eq!(value(View::Full, 554).0, "••••");
    assert!(!raw.contains("private-test"));
    let (exdest, raw) = value(View::Private, 100);
    assert_eq!(exdest, "••••");
    assert!(!raw.contains("XLON"));
    assert!(value(View::Original, 554).1.contains("private-test"));
}

#[test]
fn masked_capture_field_says_the_check_could_not_run() {
    let mut log = import(b"35=D|100=PRIVATE-VENUE|\n", Version::Fix44).unwrap();
    for e in &mut log.events {
        if let fixreagent::EventKind::Message(m) = &mut e.kind {
            m.masked_tags = vec![100];
        }
    }
    let r = analyze(log, Source::Import).unwrap();
    let p = r
        .problems
        .iter()
        .find(|p| p.rule == "field.masked")
        .unwrap();
    assert_eq!(p.severity, Severity::CouldNotCheck);
    assert!(
        p.title
            .starts_with("ExDestination (100) was hidden in the capture"),
        "{}",
        p.title
    );
    assert!(!serde_json::to_string(&r).unwrap().contains("PRIVATE-VENUE"));
}

fn test_profile(engine: &Engine, listener: &TcpListener) -> i64 {
    engine
        .save_profile(&ProfileInput {
            id: None,
            name: "Lab".into(),
            version: "FIX.4.4".into(),
            sender: "CLIENT".into(),
            target: "BROKER".into(),
            role: "initiator".into(),
            address: listener.local_addr().unwrap().to_string(),
            heartbeat: 30,
            dictionary: fixtester_desktop::engine::DictionaryInput::Keep,
        })
        .unwrap()
}
fn verify_previews(engine: &Engine, profile: i64) {
    for spec in fixreagent::catalogue() {
        let preview = engine.preview_test(profile, spec.scenario, 500);
        assert_eq!(
            preview.is_ok(),
            spec.mode != fixreagent::Mode::Observe,
            "{:?}",
            spec.scenario
        );
        if let Ok(p) = preview {
            assert_eq!(p.isolated, spec.mode == fixreagent::Mode::Isolated);
            assert_ne!(p.frames, Vec::<String>::new());
        }
    }
}

// Negative tests deliberately violate length and checksum. Inspect the original
// scalar templates up to tag 10 instead of discarding the damaged stimulus.
fn stimulus(stream: &mut TcpStream) -> String {
    let mut bytes = vec![];
    while !bytes.ends_with(b"\x0110=") {
        let mut b = [0];
        stream.read_exact(&mut b).unwrap();
        bytes.push(b[0]);
        assert!(bytes.len() < 16384);
    }
    stream.read_exact(&mut [0; 4]).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn reply_to(stream: &mut TcpStream, scenario: Scenario) {
    let first = stimulus(stream);
    let (seq, kind, fields) = match scenario {
        Scenario::Logout => (2, "5", String::new()),
        Scenario::TestRequest | Scenario::GapFill | Scenario::Reset => {
            let ping = if scenario == Scenario::TestRequest {
                first
            } else {
                stimulus(stream)
            };
            let id = ping.split('\x01').find(|v| v.starts_with("112=")).unwrap();
            (2, "0", format!("{id}|"))
        }
        Scenario::SequenceGap | Scenario::BadChecksum | Scenario::BadLength => {
            if scenario != Scenario::SequenceGap {
                assert!(stimulus(stream).contains("34=3\x01"));
            }
            (2, "2", "7=2|16=0|".into())
        }
        Scenario::MissingTestReqId => (2, "3", "45=2|371=112|372=1|373=1|".into()),
        Scenario::Resend => (1, "4", "43=Y|122=20261213-09:59:59|123=Y|36=2|".into()),
        _ => panic!("Unexpected scenario {scenario:?}"),
    };
    stream
        .write_all(&frame(&format!(
            "35={kind}|49=BROKER|56=CLIENT|34={seq}|52=20261213-10:00:00|{fields}"
        )))
        .unwrap();
}

#[test]
fn all_active_scenarios_run_on_fresh_loopback_connections_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("plans.db")).unwrap();
    let lab = engine.counterparty_lab();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let profile = test_profile(&engine, &listener);
    for spec in fixreagent::catalogue().filter(|s| s.mode != fixreagent::Mode::Observe) {
        let scenario = spec.scenario;
        let target = engine.preview_test(profile, scenario, 2000).unwrap().target;
        engine
            .counterparty(Command::Run {
                profile,
                scenario,
                target,
                reply_ms: 2000,
            })
            .unwrap();
        wait(|| lab.status().message.contains("Waiting") || !lab.status().busy);
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        assert!(stimulus(&mut stream).contains("34=1\x01"));
        stream
            .write_all(&frame(
                "35=A|49=BROKER|56=CLIENT|34=1|52=20261213-10:00:00|98=0|108=30|",
            ))
            .unwrap();
        if scenario != Scenario::Logon {
            reply_to(&mut stream, scenario);
        }
        wait(|| !lab.status().busy);
        let status = lab.status();
        assert!(status.message.ends_with("Pass"), "{scenario:?} {status:?}");
        let bytes = lab.save(status.generation).unwrap();
        let r = analyze(import(&bytes, Version::Fix44).unwrap(), Source::Replay).unwrap();
        assert!(
            r.cases
                .iter()
                .any(|c| c.spec.scenario == scenario && c.outcome == Outcome::Pass),
            "{scenario:?}"
        );
        assert!(
            !r.cases.iter().any(|c| c.outcome == Outcome::Fail),
            "{scenario:?}"
        );
    }
}

#[test]
fn run_all_uses_one_connection_per_scenario_and_scores_them_together() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("all.db")).unwrap();
    let lab = engine.counterparty_lab();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let profile = test_profile(&engine, &listener);
    let list: Vec<Scenario> = fixreagent::catalogue()
        .filter(|s| s.mode != fixreagent::Mode::Observe)
        .map(|s| s.scenario)
        .collect();
    let safe = engine.preview_all(profile, false, 2000).unwrap();
    let all = engine.preview_all(profile, true, 2000).unwrap();
    assert!(safe.frames.len() < all.frames.len() && !safe.isolated && all.isolated);
    let run = |target: String| Command::RunAll {
        profile,
        include_isolated: true,
        target,
        reply_ms: 2000,
    };
    // The safe preview does not approve the isolated scenarios.
    assert!(engine.counterparty(run(safe.target)).is_err());
    engine.counterparty(run(all.target)).unwrap();
    for &scenario in &list {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        assert!(stimulus(&mut stream).contains("34=1\x01"));
        stream
            .write_all(&frame(
                "35=A|49=BROKER|56=CLIENT|34=1|52=20261213-10:00:00|98=0|108=30|",
            ))
            .unwrap();
        if scenario != Scenario::Logon {
            reply_to(&mut stream, scenario);
        }
        // Hold the connection until the runner closes it.
        let _ = stream.read_to_end(&mut Vec::new());
    }
    wait(|| !lab.status().busy);
    let report = lab.report().unwrap();
    let count = list.len();
    for scenario in list {
        let case = report.cases.iter().find(|c| c.spec.scenario == scenario);
        assert_eq!(case.unwrap().outcome, Outcome::Pass, "{scenario:?}");
    }
    assert!(!report.cases.iter().any(|c| c.outcome == Outcome::Fail));
    let message = lab.status().message;
    let expected = format!("{count}/{count} scenarios completed");
    assert!(message.ends_with(&expected), "{message}");
}

#[test]
fn run_all_counts_a_closed_connection_as_inconclusive() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("closed.db")).unwrap();
    let lab = engine.counterparty_lab();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let profile = test_profile(&engine, &listener);
    let target = engine.preview_all(profile, false, 500).unwrap().target;
    engine
        .counterparty(Command::RunAll {
            profile,
            include_isolated: false,
            target,
            reply_ms: 500,
        })
        .unwrap();
    let safe = fixreagent::catalogue().filter(|s| s.mode == fixreagent::Mode::Active);
    let count = safe.count();
    for _ in 0..count {
        let (mut stream, _) = listener.accept().unwrap();
        assert!(stimulus(&mut stream).contains("35=A\x01"));
    }
    wait(|| !lab.status().busy);
    let message = lab.status().message;
    let expected = format!("0/{count} scenarios completed · {count} inconclusive");
    assert!(message.ends_with(&expected), "{message}");
}

#[test]
fn lost_evidence_never_establishes_a_peer_timeout() {
    let mut log = ping();
    log.events[1].kind = fixreagent::EventKind::Gap;
    let r = analyze(log, Source::Replay).unwrap();
    assert!(r.cases.iter().any(|c|c.spec.scenario==Scenario::TestRequest&&c.outcome==Outcome::Inconclusive));
    for flow in [Flow::Failed, Flow::Unconfirmed, Flow::Partial] {
        let mut log = ping();
        let fixreagent::EventKind::Message(m) = &mut log.events[0].kind else {
            unreachable!()
        };
        m.flow = flow;
        let r = analyze(log, Source::Replay).unwrap();
        assert!(r.problems.iter().any(|p| p.rule == "session.test_request"
            && p.severity == Severity::CouldNotCheck
            && p.direction == Direction::Unknown));
        assert!(!r.cases.iter().any(|c| c.outcome == Outcome::Fail));
    }
}

fn replay_command(generation: u64, tags: Option<&str>) -> Command {
    Command::Replay {
        generation,
        custom_tags: tags.map(str::to_owned),
    }
}

fn custom_tag_recording() -> Vec<u8> {
    let mut log = Recording::new(
        &Profile::standard(Version::Fix44),
        Policy::default(),
        0,
        vec![],
    );
    for (flow, body) in [
        (
            Flow::Sent,
            "35=1|49=C|56=B|34=1|52=20261213-10:00:00|112=PING|9001=x|",
        ),
        (
            Flow::Received,
            "35=0|49=B|56=C|34=1|52=20261213-10:00:00|112=PING|9001=y|",
        ),
        (
            Flow::Received,
            "35=8|49=B|56=C|34=2|52=20261213-10:00:00|37=O|17=E|150=0|39=0|55=ABC|54=1|151=2|14=0|6=0|453=1|448=P|9002=desk|447=D|452=3|",
        ),
    ] {
        log.push_message(0, RecordedMessage::wire(flow, frame(body)))
            .unwrap();
    }
    let mut bytes = vec![];
    log.write(&mut bytes).unwrap();
    bytes
}

#[test]
fn exceptions_are_scoped_reversible_and_keep_the_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("exceptions.db")).unwrap();
    let lab = engine.counterparty_lab();
    lab.import(
        b"35=D|109=CLIENT|54=Z|38=ABC|9001=DESK|\n35=8|109=CLIENT|".to_vec(),
        Version::Fix44,
    )
    .unwrap();
    wait(|| !lab.status().busy);
    let original = lab.save(lab.status().generation).unwrap();
    let replay = |tags| engine.counterparty(replay_command(lab.status().generation, Some(tags)));
    for bad in ["D:0", "D:109=x", "D:9001", "*:109", "9001,0", "109"] {
        let error = replay(bad).unwrap_err().to_string();
        assert!(error.contains("Edit or remove"), "{error}");
    }
    for (tags, severity) in [("9001, D:109", Severity::Note), ("", Severity::MustFix)] {
        replay(tags).unwrap();
        wait(|| !lab.status().busy);
        let report = lab.report().unwrap();
        let problem = |kind: &str, tag| {
            report
                .problems
                .iter()
                .find(|p| p.kind == kind && p.tag == Some(tag))
                .unwrap()
        };
        assert_eq!(problem("D", 109).severity, severity);
        assert_eq!(problem("8", 109).severity, Severity::MustFix);
        assert_eq!(problem("D", 38).severity, Severity::MustFix);
        assert_eq!(problem("D", 54).severity, Severity::MustFix);
        assert_eq!(report.custom_tags, tags);
        assert_eq!(lab.save(lab.status().generation).unwrap(), original);
    }
}

#[test]
fn custom_tags_rescore_both_directions_without_rewriting_the_capture() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("extensions.db")).unwrap();
    let lab = engine.counterparty_lab();
    let bytes = custom_tag_recording();
    lab.import(bytes.clone(), Version::Fix44).unwrap();
    wait(|| !lab.status().busy);
    let strict = lab.report().unwrap();
    let party = strict.problems.iter().find(|p| p.tag == Some(447)).unwrap();
    assert!(party.title.contains("outside the Parties group"));
    assert_eq!(party.rule, "field.disallowed");
    let replay = |tags| engine.counterparty(replay_command(lab.status().generation, Some(tags)));
    engine
        .counterparty(Command::Baseline {
            generation: lab.status().generation,
        })
        .unwrap();
    replay("9002, 9001, 9001").unwrap();
    wait(|| !lab.status().busy);
    let report = lab.report().unwrap();
    assert!(
        !report
            .problems
            .iter()
            .any(|p| matches!(p.tag, Some(447 | 452 | 9001 | 9002)))
    );
    assert_ne!(strict.digest, report.digest);
    assert_eq!(report.custom_tags, "9001, 9002");
    assert!(lab.status().comparison.contains("matching profiles"));
    for case in [Scenario::PeerMessage, Scenario::TestRequest] {
        assert!(
            report
                .cases
                .iter()
                .any(|c| c.spec.scenario == case && c.outcome == Outcome::Pass)
        );
    }
    let detail = report.inspect(3, None, View::Full).unwrap();
    for tag in [447, 9002] {
        assert!(
            detail
                .fields
                .iter()
                .any(|f| f.tag == tag && f.path.first().is_some_and(|e| e.group == 453))
        );
    }
    assert_eq!(lab.save(lab.status().generation).unwrap(), bytes);
    let generation = lab.status().generation;
    for bad in [
        "447",
        "0",
        "9001,abc",
        "9001,,9002",
        "9001=foo",
        "9001,35",
        "4294967296",
        "447=",
        "=N",
        "448=N",
        "35=ZZ",
    ] {
        assert!(replay(bad).is_err(), "{bad}");
        assert_eq!(lab.status().generation, generation);
    }
    replay("").unwrap();
    wait(|| !lab.status().busy);
    let restored = lab.report().unwrap();
    assert_eq!(restored.digest, strict.digest);
    assert!(restored.problems.iter().any(|p| p.tag == Some(9001)));
}

#[test]
fn party_source_explains_version_specific_values_and_group_order() {
    for (version, valid, invalid) in [(Version::Fix43, "D", "G"), (Version::Fix44, "G", "Z")] {
        let check = |fields: &str| {
            let bytes = format!("35=8|453=1|448=P|{fields}|");
            analyze(import(bytes.as_bytes(), version).unwrap(), Source::Import).unwrap()
        };
        assert!(
            !check(&format!("447={valid}|452=3"))
                .problems
                .iter()
                .any(|p| p.tag == Some(447))
        );
        let report = check(&format!("447={invalid}|452=3"));
        let problem = report.problems.iter().find(|p| p.tag == Some(447)).unwrap();
        assert_eq!(problem.rule, "field.enum");
        assert!(problem.fix.contains("D (Proprietary)"));
        assert_eq!(problem.fix.contains("G (MIC)"), version == Version::Fix44);
        let order = check("452=3|447=D");
        assert!(
            order
                .problems
                .iter()
                .any(|p| p.rule == "group.order" && p.fix.contains("448, 447, 452"))
        );
    }
}

#[test]
fn agreed_values_accept_lei_party_sources_only_when_listed() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(&dir.path().join("values.db")).unwrap();
    let lab = engine.counterparty_lab();
    let sources = |observed: &[&str]| {
        let report = lab.report().unwrap();
        let hits: Vec<_> = report
            .problems
            .iter()
            .filter(|p| p.tag == Some(447))
            .flat_map(|p| p.hits.iter().map(|h| h.observed.clone()))
            .collect();
        assert_eq!(hits, observed);
    };
    for version in [Version::Fix43, Version::Fix44] {
        let log = b"35=8|453=2|448=A|447=D|452=1|448=B|447=N|452=3|\n35=8|453=1|448=A|447=D|452=1|\n35=8|453=1|448=A|447=Z|452=1|";
        lab.import(log.to_vec(), version).unwrap();
        wait(|| !lab.status().busy);
        sources(&["N", "Z"]);
        let strict = lab.report().unwrap();
        let problem = strict.problems.iter().find(|p| p.tag == Some(447)).unwrap();
        assert!(
            problem
                .fix
                .contains("enter 447=N in Allowed tags and values")
        );
        for (list, shown, remaining) in [
            ("447=N, 9001,447=N", "9001, 447=N", &["Z"][..]),
            ("", "", &["N", "Z"][..]),
        ] {
            engine
                .counterparty(replay_command(lab.status().generation, Some(list)))
                .unwrap();
            wait(|| !lab.status().busy);
            assert_eq!(lab.report().unwrap().custom_tags, shown);
            sources(remaining);
        }
        assert_eq!(lab.report().unwrap().digest, strict.digest);
    }
}

fn problem_text(version: Version, body: &str, rule: &str, tag: u32) -> String {
    let report = analyze(import(body.as_bytes(), version).unwrap(), Source::Import).unwrap();
    let p = report
        .problems
        .iter()
        .find(|p| p.rule == rule && p.tag == Some(tag))
        .unwrap_or_else(|| panic!("{rule} {tag}: {:?}", report.problems));
    assert_eq!(p.severity, Severity::MustFix);
    format!("{} | {}", p.title, p.what)
}

const LATER: &str = "valid in higher versions (FIX.4.3 and FIX.4.4)";

#[test]
fn fields_name_the_versions_that_allow_them_in_the_message() {
    let (v42, v44) = (Version::Fix42, Version::Fix44);
    let parties = "35=8|453=1|448=P|447=D|452=3|";
    for (version, body, rule, tag, expected) in [
        (
            v42,
            parties,
            "field.version",
            453,
            format!("NoPartyIDs (453) is not part of FIX.4.2, but is {LATER}"),
        ),
        (
            v42,
            parties,
            "field.version",
            447,
            format!("PartyIDSource (447) is not part of FIX.4.2, but is {LATER}"),
        ),
        // Defined later, but not for this message.
        (
            v42,
            "35=0|447=D|",
            "field.version",
            447,
            format!("The field is {LATER}, but not for Heartbeat (35=0)"),
        ),
        // Defined in FIX 4.2, but allowed in this message only later.
        (
            v42,
            "35=8|118=5|",
            "field.disallowed",
            118,
            format!("in ExecutionReport (35=8), but is {LATER}"),
        ),
        // Removed later.
        (
            v44,
            "35=8|20=0|",
            "field.version",
            20,
            "ExecTransType (20) is not part of FIX.4.4, but is valid in a lower version (FIX.4.2)"
                .into(),
        ),
    ] {
        let text = problem_text(version, body, rule, tag);
        assert!(text.contains(&expected), "{text}");
    }
    // Allowed in this message here, but in another place only later.
    for (body, tag) in [
        ("35=J|159=5|", 159),
        ("35=d|711=1|311=X|309=Y|", 311),
        ("35=d|711=1|311=X|309=Y|", 309),
    ] {
        let text = problem_text(v42, body, "field.disallowed", tag);
        assert!(text.contains("but is valid in"), "{text}");
        assert!(text.contains("FIX.4.4"), "{text}");
    }
    // Misplaced in every version: no claim about other versions. PartySubID (523)
    // has another parent group in FIX 4.4, but that group is not in the message.
    let cut = "35=8|453=1|448=P|447=D|9001=X|452=3|523=Y|";
    for (version, body, tag) in [
        (Version::Fix43, "35=8|447=D|", 447),
        (Version::Fix43, "35=8|523=X|", 523),
        (v44, "35=8|523=X|", 523),
        (Version::Fix43, cut, 523),
    ] {
        let text = problem_text(version, body, "field.disallowed", tag);
        assert!(!text.contains("valid in"), "{text}");
    }
}

#[test]
fn values_and_message_types_name_the_versions_that_define_them() {
    let text = problem_text(Version::Fix42, "35=AE|", "message.type", 35);
    assert!(
        text.contains(&format!("35=AE (TradeCaptureReport) is {LATER}")),
        "{text}"
    );
    let text = problem_text(Version::Fix42, "35=8|150=F|", "field.enum", 150);
    assert!(
        text.contains(&format!("150=F (Trade) is {LATER}")),
        "{text}"
    );
    // Private mode shows this text and hides party values, so 447=G is not named.
    let party = |code| {
        let body = format!("35=8|453=1|448=P|447={code}|452=3|");
        problem_text(Version::Fix43, &body, "field.enum", 447)
    };
    assert!(party("G").contains("A value sent here is valid in a higher version (FIX.4.4)"));
    assert!(!party("G").contains("447=G"));
    assert!(!party("Z").contains("valid in"));
    let two = "35=8|453=2|448=P|447=Z|452=3|448=Q|447=G|452=1|";
    let text = problem_text(Version::Fix43, two, "field.enum", 447);
    assert!(text.contains("a higher version (FIX.4.4)"), "{text}");
}
