//! The session fault suite over real TCP, with a FIXTester Workstation session as the peer.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use fixtester_desktop::counterparty::session_faults::{
    Config, Outcome, Preview, Report, Scenario, Secret, Side,
};
use fixtester_desktop::counterparty::{Command, Direction, Severity};
use fixtester_desktop::engine::{Engine, ProfileInput};
use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn wait(seconds: u64, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(seconds), "timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn free_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

fn engine(dir: &tempfile::TempDir, name: &str) -> Engine {
    Engine::open(&dir.path().join(name)).unwrap()
}

fn profile(engine: &Engine, role: &str, version: &str, address: &str) -> i64 {
    let (sender, target) = match role {
        "initiator" => ("CLIENT", "VENUE"),
        _ => ("VENUE", "CLIENT"),
    };
    engine
        .save_profile(&ProfileInput {
            id: None,
            name: format!("Faults {role}"),
            version: version.into(),
            sender: sender.into(),
            target: target.into(),
            role: role.into(),
            address: address.into(),
            heartbeat: 1,
            dictionary: fixtester_desktop::engine::DictionaryInput::Keep,
        })
        .unwrap()
}

fn config(profile: i64, only: Option<Scenario>) -> Config {
    Config {
        profile,
        only,
        disruptive: true,
        reply_ms: 2000,
        connect_ms: 3000,
        first_seq: 1,
        username: String::new(),
        password: Secret(String::new()),
        target: String::new(),
    }
}

fn start(engine: &Engine, mut config: Config) -> Preview {
    let preview = engine.preview_faults(&config).unwrap();
    config.target.clone_from(&preview.target);
    engine.counterparty(Command::SessionFaults(config)).unwrap();
    preview
}

fn finish(engine: &Engine) -> Arc<Report> {
    let lab = engine.counterparty_lab();
    wait(110, || !lab.status().busy);
    lab.faults().expect("a report")
}

/// Runs every scenario of `side` against a Workstation session of the other role.
fn against_workstation(side: Side, version: &str) -> (Engine, Arc<Report>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let tester = engine(&dir, "tester.db");
    let peer = Arc::new(engine(&dir, "peer.db"));
    let address = free_address();
    let (ours, theirs) = match side {
        Side::Client => ("initiator", "acceptor"),
        Side::Venue => ("acceptor", "initiator"),
    };
    let id = profile(&tester, ours, version, &address);
    let peer_id = profile(&peer, theirs, version, &address);
    let over = Arc::new(AtomicBool::new(false));
    // A Workstation initiator does not connect again by itself. A real one does.
    let keeper = {
        let (peer, over) = (peer.clone(), over.clone());
        thread::spawn(move || {
            while !over.load(Ordering::Relaxed) {
                let _ = peer.start_session(peer_id, false);
                thread::sleep(Duration::from_millis(50));
            }
            peer.force_stop_session(peer_id);
        })
    };
    start(&tester, config(id, None));
    let report = finish(&tester);
    over.store(true, Ordering::Relaxed);
    keeper.join().unwrap();
    (tester, report, dir)
}

/// Where the Workstation session of FIXTester itself does not follow the FIX session test cases.
/// The suite must say so. Remove an entry when the engine is corrected.
const OWN_DEVIATIONS: [Scenario; 8] = [
    Scenario::GarbageBytes,
    Scenario::BadBodyLength,
    Scenario::DuplicateTag,
    Scenario::EmptyValue,
    Scenario::WrongType,
    Scenario::WrongGroupCount,
    Scenario::UnknownTag,
    Scenario::UnknownMsgType,
];

fn check_workstation_run(side: Side, version: &str) {
    let (tester, report, _dir) = against_workstation(side, version);
    assert_eq!(report.version, version);
    let mut run = 0;
    for r in &report.results {
        let expected = if OWN_DEVIATIONS.contains(&r.scenario) {
            Outcome::Fail
        } else if matches!(
            r.scenario,
            Scenario::LogonWrongCredentials | Scenario::LogonMissingCredentials
        ) {
            Outcome::Skipped
        } else {
            Outcome::Pass
        };
        assert_eq!(r.outcome, expected, "{side:?} {version} {r:#?}");
        assert_ne!(r.reason, "");
        if expected != Outcome::Skipped {
            run += 1;
            assert!(r.transcript.iter().any(|l| l.sent) && r.transcript.iter().any(|l| !l.sent));
        }
    }
    assert!(run >= 36, "{run}");

    // The messages reach the usual results. Only the suite verdicts are problems.
    let lab = tester.counterparty_lab();
    let check = || {
        let results = lab.report().unwrap();
        let problems: Vec<_> = results
            .problems
            .iter()
            .map(|p| (p.severity, p.direction, p.rule.clone()))
            .collect();
        assert_eq!(problems.len(), OWN_DEVIATIONS.len(), "{problems:?}");
        assert!(problems.iter().all(|(severity, direction, rule)| {
            *severity == Severity::MustFix
                && *direction == Direction::Received
                && rule.starts_with("fault.")
        }));
        lab.status().generation
    };
    let generation = check();
    tester
        .counterparty(Command::Replay {
            generation,
            custom_tags: None,
        })
        .unwrap();
    wait(10, || !lab.status().busy);
    assert!(check() > generation);
}

#[test]
fn an_acceptor_peer_is_judged_over_tcp() {
    check_workstation_run(Side::Client, "FIX.4.4");
}

#[test]
fn a_connecting_peer_is_judged_over_tcp() {
    check_workstation_run(Side::Venue, "FIX.4.4");
}

#[test]
fn each_other_version_is_judged_over_tcp() {
    check_workstation_run(Side::Client, "FIX.4.2");
    check_workstation_run(Side::Venue, "FIX.4.3");
}

#[test]
fn a_changed_preview_a_used_profile_or_a_used_address_stops_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let tester = engine(&dir, "tester.db");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let id = profile(&tester, "acceptor", "FIX.4.4", &address);
    let safe = Config {
        disruptive: false,
        ..config(id, None)
    };
    let preview = tester.preview_faults(&safe).unwrap();
    assert!(!preview.isolated);
    let all = Config {
        target: preview.target.clone(),
        ..config(id, None)
    };
    assert!(tester.preview_faults(&all).unwrap().isolated);
    // The approval of the safe set does not cover the disruptive one.
    let error = tester
        .counterparty(Command::SessionFaults(all))
        .unwrap_err()
        .to_string();
    assert!(error.contains("Preview the test again"), "{error}");
    // Another process has the address.
    start(&tester, safe.clone());
    let lab = tester.counterparty_lab();
    wait(10, || !lab.status().busy);
    let message = lab.status().message;
    assert!(message.contains("Cannot listen on"), "{message}");
    assert!(lab.faults().is_none());
    drop(listener);
    // Workstation has the profile.
    tester.start_session(id, false).unwrap();
    assert!(
        tester
            .counterparty(Command::SessionFaults(Config {
                target: preview.target,
                ..safe.clone()
            }))
            .is_err()
    );
    tester.force_stop_session(id);
    // A profile in use elsewhere keeps its sequence numbers. The suite would break them.
    wait(10, || tester.set_sequences(id, 7, 7).is_ok());
    let error = tester.preview_faults(&safe).unwrap_err().to_string();
    assert!(error.contains("both sequences at 1"), "{error}");
}

#[test]
fn an_absent_peer_and_a_stop_leave_no_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let tester = engine(&dir, "tester.db");
    let lab = tester.counterparty_lab();
    let id = profile(&tester, "acceptor", "FIX.4.4", &free_address());
    start(
        &tester,
        Config {
            connect_ms: 1000,
            ..config(id, None)
        },
    );
    let report = finish(&tester);
    assert_eq!(report.results[0].outcome, Outcome::Inconclusive);
    assert!(report.results[0].reason.contains("did not connect"));
    assert_eq!(report.count(Outcome::Pass) + report.count(Outcome::Fail), 0);
    assert_eq!(report.count(Outcome::Skipped), report.results.len() - 1);

    // The peer accepts the connection and never answers. The operator stops the run.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let id = profile(&tester, "initiator", "FIX.4.4", &address);
    start(
        &tester,
        Config {
            reply_ms: 60_000,
            ..config(id, None)
        },
    );
    let _held = listener.accept().unwrap();
    // The profile belongs to the run until it ends.
    assert!(tester.start_session(id, false).is_err());
    tester.counterparty(Command::Stop).unwrap();
    let report = finish(&tester);
    assert_eq!(report.results[0].outcome, Outcome::Inconclusive);
    assert!(report.results[0].reason.contains("Stopped"));
    assert!(report.results[1].reason.starts_with("Not run."));
    assert_eq!(report.count(Outcome::Pass) + report.count(Outcome::Fail), 0);
    tester.counterparty(Command::Clear).unwrap();
    assert!(lab.faults().is_none());
}

#[test]
fn credentials_go_to_the_peer_and_to_no_report() {
    let dir = tempfile::tempdir().unwrap();
    let tester = engine(&dir, "tester.db");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let id = profile(&tester, "initiator", "FIX.4.4", &address);
    let settings = Config {
        username: "desk".into(),
        password: Secret("OPEN|SESAME".into()),
        ..config(id, Some(Scenario::Logout))
    };
    let preview = start(&tester, settings.clone());
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut seen = String::new();
    let mut buffer = [0; 1024];
    while !seen.contains("OPEN|SESAME") {
        let n = stream.read(&mut buffer).unwrap();
        assert!(n > 0, "{seen}");
        seen.push_str(&String::from_utf8_lossy(&buffer[..n]));
    }
    drop(stream);
    let report = finish(&tester);
    let lab = tester.counterparty_lab();
    let shown = format!(
        "{:?} {} {} {} {}",
        settings,
        serde_json::to_string(&preview).unwrap(),
        serde_json::to_string(&*report).unwrap(),
        serde_json::to_string(&*lab.report().unwrap()).unwrap(),
        lab.status().message,
    );
    // A part of it is a leak too.
    assert!(!shown.contains("SESAME"), "{shown}");
}
