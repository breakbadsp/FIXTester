//! Runs the OMS outage test of the `fixtester` binary against an OMS over TCP that keeps its
//! messages, loses them, or stays away.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::counterparty::Command as Test;
use fixtester_desktop::counterparty::oms::{Config, Outage, Outcome};
use fixtester_desktop::load::LoadCoordinator;
use fixtester_desktop::model::Profile;
use fixtester_desktop::store::{SavedProfile, Store};
use fixtester_desktop::transport::{Sessions, StartOptions};
use serde_json::{Value, json};

#[path = "support/outage_oms.rs"]
mod outage_oms;
use outage_oms::{Habit, Oms};

struct Bench {
    dir: tempfile::TempDir,
    version: Version,
    inbound: SocketAddr,
    venue: SocketAddr,
    _oms: Oms,
}

impl Bench {
    fn new(version: Version, habit: Habit) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bind = || TcpListener::bind("127.0.0.1:0").unwrap();
        let inbound = bind();
        let venue = bind().local_addr().unwrap();
        let restart = dir.path().join("restart");
        Self {
            version,
            inbound: inbound.local_addr().unwrap(),
            venue,
            _oms: Oms::start(inbound, venue, version, habit, restart),
            dir,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self, outage: &str, command: &str) -> Value {
        let version = self.version.begin_string();
        json!({
            "client": {"version": version, "sender": "CLIENT", "target": "OMS",
                "address": self.inbound.to_string()},
            "venue": {"version": version, "sender": "VENUE", "target": "OMS",
                "address": self.venue.to_string()},
            "restart_sequences": true,
            "connect_timeout_ms": 10_000,
            "oms": {"outage": outage, "reconnect_ms": 10_000, "profile": {
                "symbols": "ACME", "suite": {
                    "system": {"restart_command": command},
                    "all": {"qty": "100", "price": "10.25", "reply_ms": "8000"}}}},
        })
    }

    /// Runs the binary and checks its exit code and output.
    #[track_caller]
    fn run(&self, config: &Value, args: &[&str], code: i32, texts: &[&str]) -> String {
        std::fs::write(self.path("suite.json"), config.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_fixtester"))
            .current_dir(self.dir.path())
            .args(["--data-dir", "data", "--suite-config", "suite.json"])
            .args(["--suite-report-out", "now.json"])
            .args(args)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8(text).unwrap();
        assert_eq!(output.status.code(), Some(code), "{text}");
        for part in texts {
            assert!(text.contains(part), "missing {part:?} in:\n{text}");
        }
        text
    }

    fn suite(&self) -> Value {
        let file = std::fs::read(self.path("now.json")).unwrap();
        let report: Value = serde_json::from_slice(&file).unwrap();
        report["suites"][0].clone()
    }
}

/// The messages of one result that match all parts.
fn count(result: &Value, sent: bool, parts: &[&str]) -> usize {
    let lines = result["transcript"].as_array().unwrap().iter();
    lines
        .filter(|line| line["sent"] == sent)
        .filter(|line| {
            let raw = line["raw"].as_str().unwrap();
            parts.iter().all(|part| raw.contains(part))
        })
        .count()
}

#[test]
fn an_oms_that_keeps_its_messages_passes_each_outage_in_every_version() {
    thread::scope(|scope| {
        for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
            scope.spawn(move || {
                let bench = Bench::new(version, Habit::Correct);
                let good = "4 passed · 0 failed · 0 inconclusive · 0 skipped";
                let output = bench.run(
                    &bench.config("all", ""),
                    &[],
                    0,
                    &["OMS outage test", good, "the peer asked for a resend"],
                );
                assert!(!output.contains("sent a gap fill"), "{output}");
                let suite = bench.suite();
                assert_eq!(suite["name"], "oms_outage");
                let results = suite["results"].as_array().unwrap();
                let ids: Vec<_> = results.iter().map(|r| r["id"].as_str().unwrap()).collect();
                let all = [
                    "client_leg",
                    "venue_leg",
                    "both_client_first",
                    "both_venue_first",
                ];
                assert_eq!(ids, all);
                // The venue went on filling: its fills came again with PossDupFlag, both to the
                // OMS and from it.
                assert!(count(&results[0], false, &["|35=8|", "|43=Y|"]) > 0);
                assert!(count(&results[1], true, &["|35=8|", "|43=Y|"]) > 0);
                // Every order reached the venue, and none is left open.
                for result in results {
                    assert_eq!(count(result, true, &["|35=D|"]), 8);
                    assert_eq!(count(result, true, &["|35=8|", "|151=0|", "|37="]), 8);
                }
            });
        }
    });
}

#[test]
fn an_oms_that_skips_the_missed_messages_fails_and_the_baseline_shows_it() {
    let good = Bench::new(Version::Fix44, Habit::Correct);
    good.run(&good.config("client", ""), &[], 0, &["1 passed"]);
    let bench = Bench::new(Version::Fix44, Habit::LosesMessages);
    std::fs::copy(good.path("now.json"), bench.path("good.json")).unwrap();
    let texts = [
        "0 passed · 1 failed",
        "Worse than the baseline (1)",
        "client_leg · Pass -> Fail",
        "with a gap fill",
    ];
    let args = ["--suite-baseline", "good.json"];
    bench.run(&bench.config("client", ""), &args, 1, &texts);
}

#[test]
fn the_restart_command_of_the_profile_restarts_the_oms() {
    let bench = Bench::new(Version::Fix44, Habit::Correct);
    let config = bench.config("restart_command", "touch restart");
    bench.run(&config, &[], 0, &["1 passed · 0 failed"]);
    assert_eq!(bench.suite()["results"][0]["id"], "restart");
}

#[test]
fn a_restart_that_does_not_work_is_inconclusive_with_its_reason() {
    thread::scope(|scope| {
        for (habit, command, text) in [
            (
                Habit::Correct,
                "exit 3",
                "The restart command failed: exit status: 3.",
            ),
            (Habit::StaysDown, "touch restart", "did not log on again"),
        ] {
            scope.spawn(move || {
                let bench = Bench::new(Version::Fix44, habit);
                let config = bench.config("restart_command", command);
                bench.run(&config, &[], 2, &["CUT SHORT", text]);
                let result = &bench.suite()["results"][0];
                assert_eq!(result["outcome"], "Inconclusive");
            });
        }
    });
}

#[test]
fn an_outage_test_without_its_settings_is_refused() {
    let bench = Bench::new(Version::Fix44, Habit::Correct);
    let refused = |config: &Value, text: &str| {
        bench.run(config, &[], 2, &[text]);
        assert!(!bench.path("now.json").exists());
    };
    refused(
        &bench.config("restart_command", " "),
        "Enter the restart command",
    );
    refused(&bench.config("reboot", ""), "unknown variant");
    for (key, value) in [("only", json!("full_fill")), ("together", json!(3))] {
        let mut config = bench.config("client", "");
        config["oms"][key] = value;
        refused(&config, "An outage test has its own orders");
    }
    let mut config = bench.config("client", "");
    config["oms"]["reconnect_ms"] = json!(u64::MAX);
    refused(&config, "Enter a reconnect time of up to 1 hour.");
}

/// Waits up to 60 s, because other tests use the CPU at the same time.
fn wait(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "Timed out.");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A session that adopts the numbers of the peer at each Logon would hide what was lost, or
/// lose what the OMS still has to send.
#[test]
fn auto_match_does_not_skip_the_messages_of_an_outage() {
    let bench = Bench::new(Version::Fix44, Habit::Correct);
    let mut store = Store::open(&bench.path("auto.sqlite3")).unwrap();
    let mut sessions = Sessions::default();
    let options = StartOptions {
        auto_match: true,
        ..StartOptions::default()
    };
    let sides = [
        ("CLIENT", Role::Initiator, bench.inbound),
        ("VENUE", Role::Acceptor, bench.venue),
    ];
    let [client, venue] = sides.map(|(sender, role, address)| {
        let profile = Profile {
            name: sender.into(),
            version: Version::Fix44,
            sender: sender.into(),
            target: "OMS".into(),
            role,
            address,
            heartbeat: 30,
            dictionary: None,
        };
        let id = store.save_profile(None, &profile).unwrap();
        let saved = SavedProfile { id, profile };
        sessions
            .start_with_options(&store, saved, &options)
            .unwrap();
        id
    });
    let active = |id: &i64| sessions.handle(*id).unwrap().active();
    wait(|| [client, venue].iter().all(active));
    let config = Config {
        client,
        venue,
        symbol: "ACME".into(),
        side: "1".into(),
        qty: 100,
        price: "10.25".into(),
        reply_ms: 8_000,
        outage: Some(Outage::All),
        ..Config::default()
    };
    let load = LoadCoordinator::default();
    let test = Test::Suite(config);
    store.counterparty(&sessions, &load, test).unwrap();
    wait(|| !store.lab.status().busy);
    let report = store.lab.suite().unwrap();
    for result in &report.results {
        assert_eq!(result.outcome, Outcome::Pass, "{}", result.reason);
    }
}
