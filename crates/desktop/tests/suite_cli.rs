//! Runs the `fixtester` binary with `--suite-config` against a relay OMS over TCP.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::model::Profile;
use fixtester_desktop::store::{Direction, Filter, Store};
use serde_json::{Value, json};

#[allow(dead_code)]
#[path = "support/wire.rs"]
mod wire;
use wire::Wire;

struct Bench {
    dir: tempfile::TempDir,
    inbound: TcpListener,
    venue: SocketAddr,
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// An OMS process that accepts the client, then connects to the venue.
struct Oms {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Oms {
    fn stop_after(&self, time: Duration) {
        let stop = Arc::clone(&self.stop);
        thread::spawn(move || {
            thread::sleep(time);
            stop.store(true, Ordering::Relaxed);
        });
    }
}

impl Drop for Oms {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

impl Bench {
    fn new() -> Self {
        let inbound = TcpListener::bind("127.0.0.1:0").unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        Self {
            dir: tempfile::tempdir().unwrap(),
            inbound,
            venue: free.local_addr().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn oms(&self, drop_fill: bool) -> Oms {
        let side = |sender: &str, target: &str, role, address| Profile {
            name: "relay".into(),
            version: Version::Fix44,
            sender: sender.into(),
            target: target.into(),
            role,
            address,
            heartbeat: 30,
            dictionary: None,
        };
        let client = side(
            "CLIENT",
            "OMS",
            Role::Initiator,
            self.inbound.local_addr().unwrap(),
        );
        let venue = side("VENUE", "OMS", Role::Acceptor, self.venue);
        let listener = self.inbound.try_clone().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut client = Wire::new(listener.accept().unwrap().0, &client);
            client.receive(b"A", 1);
            client.logon(1, false);
            let stream = TcpStream::connect(venue.address).unwrap();
            let mut venue = Wire::new(stream, &venue);
            venue.logon(1, false);
            venue.receive(b"A", 1);
            wire::relay(client, venue, drop_fill, &flag);
        });
        Oms {
            stop,
            thread: Some(thread),
        }
    }

    fn config(&self, only: Option<&str>) -> Value {
        // A disk stall beside a build delays a reply by seconds. Only a dropped fill waits this long.
        json!({
            "client": {"name": "OMS inbound", "version": "FIX.4.4", "sender": "CLIENT",
                "target": "OMS", "address": self.inbound.local_addr().unwrap().to_string()},
            "venue": {"version": "4.4", "sender": "VENUE", "target": "OMS",
                "address": self.venue.to_string()},
            "restart_sequences": true,
            "connect_timeout_ms": 10_000,
            "oms": {"symbol": "ACME", "side": "1", "qty": 100, "price": "10.25",
                "reply_ms": 8000, "only": only},
        })
    }

    fn run(&self, config: &Value, args: &[&str]) -> Outcome {
        std::fs::write(self.path("suite.json"), config.to_string()).unwrap();
        // File names follow a flag and resolve in the test folder.
        let output = Command::new(env!("CARGO_BIN_EXE_fixtester"))
            .current_dir(self.dir.path())
            .args(["--data-dir", "data", "--suite-config", "suite.json"])
            .args(args)
            .output()
            .unwrap();
        Outcome {
            code: output.status.code().expect("exit code"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn json(&self, name: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.path(name)).unwrap()).unwrap()
    }

    fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }
}

impl Outcome {
    #[track_caller]
    fn expect(self, code: i32, text: &str) -> Self {
        assert_eq!(self.code, code, "{}\n{}", self.stdout, self.stderr);
        let all = format!("{}{}", self.stdout, self.stderr);
        assert!(all.contains(text), "missing {text:?} in:\n{all}");
        self
    }
}

#[test]
fn a_passing_run_saves_a_private_report_and_logs_out() {
    let bench = Bench::new();
    let config = bench.config(Some("full_fill"));

    let oms = bench.oms(false);
    let run = bench
        .run(&config, &["--suite-report-out", "good.json"])
        .expect(0, "1 passed · 0 failed");
    assert!(run.stderr.contains("starting Suite"), "{}", run.stderr);
    assert!(
        run.stderr
            .contains("INFO fixtester::conformance: OMS regression starting"),
        "{}",
        run.stderr
    );
    assert_eq!(
        run.stderr
            .matches("INFO fixtester::app: FIXTester stopped")
            .count(),
        1,
        "{}",
        run.stderr
    );
    drop(oms);
    let good = bench.json("good.json");
    assert_eq!(good["format_version"], 1);
    assert_eq!(good["tool"], fixtester_desktop::VERSION);
    let suite = &good["suites"][0];
    assert_eq!(suite["name"], "oms_regression");
    assert_eq!(
        suite["sessions"][0],
        json!({"leg": "client", "name": "OMS inbound", "version": "FIX.4.4"})
    );
    assert_eq!(suite["results"][0]["id"], "full_fill");
    assert_eq!(suite["results"][0]["outcome"], "Pass");
    let order = suite["results"][0]["transcript"][0]["raw"]
        .as_str()
        .unwrap();
    assert!(order.contains("|35=D|"), "{order}");
    // The report holds order data.
    let mode = std::fs::metadata(bench.path("good.json")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    // Each session ended with a Logout.
    let store = Store::open(&bench.path("data/fixtester.sqlite3")).unwrap();
    for saved in store.profiles().unwrap() {
        let history = store.history(saved.id, &Filter::default(), None).unwrap();
        assert!(
            history
                .iter()
                .any(|e| e.kind == "5" && e.direction == Direction::Sent),
            "{}",
            saved.profile.name
        );
    }
}

#[test]
fn a_saved_run_is_the_baseline_of_the_next_build() {
    let bench = Bench::new();
    let config = bench.config(Some("full_fill"));
    let oms = bench.oms(false);
    bench
        .run(&config, &["--suite-report-out", "good.json"])
        .expect(0, "Each scenario passed.");
    drop(oms);

    // The next build drops a fill.
    let oms = bench.oms(true);
    let args = [
        "--suite-baseline",
        "good.json",
        "--suite-report-out",
        "bad.json",
        "--suite-junit-out",
        "bad.xml",
    ];
    let run = bench
        .run(&config, &args)
        .expect(1, "Worse than the baseline (1)");
    assert!(run.stdout.contains("full_fill · Pass -> Fail"));
    assert!(run.stdout.contains("No ExecutionReport Full fill"));
    drop(oms);
    assert_eq!(
        bench.json("bad.json")["comparison"]["deltas"][0]["change"],
        "regressed"
    );
    assert!(
        bench
            .text("bad.xml")
            .contains("failures=\"1\" errors=\"0\"")
    );

    // With that run as the baseline, the failure is known, except in a strict run.
    let args = ["--suite-baseline", "bad.json", "--suite-junit-out", "k.xml"];
    let oms = bench.oms(true);
    let run = bench.run(&config, &args).expect(0, "No scenario changed.");
    assert!(run.stdout.contains("0 passed · 1 failed"), "{}", run.stdout);
    drop(oms);
    assert!(
        bench
            .text("k.xml")
            .contains("failures=\"0\" errors=\"0\" skipped=\"1\"")
    );
    let oms = bench.oms(true);
    bench
        .run(&config, &[&args[..], &["--suite-strict"]].concat())
        .expect(1, "not as expected");
    drop(oms);
    assert!(
        bench
            .text("k.xml")
            .contains("failures=\"1\" errors=\"0\" skipped=\"0\"")
    );
    let oms = bench.oms(false);
    bench.run(&config, &args).expect(0, "Newly fixed (1)");
    drop(oms);
}

#[test]
fn a_run_with_several_orders_compares_with_a_run_of_one_order_at_a_time() {
    let bench = Bench::new();
    let mut config = bench.config(Some("full_fill"));
    let oms = bench.oms(false);
    bench
        .run(&config, &["--suite-report-out", "one.json"])
        .expect(0, "1 passed");
    drop(oms);
    assert!(bench.json("one.json")["suites"][0].get("mixed").is_none());

    // The seed is in the text and in the report, so a person can repeat the mix.
    let _oms = bench.oms(true);
    config["oms"]["together"] = json!(5);
    config["oms"]["seed"] = json!(42);
    let args = [
        "--suite-baseline",
        "one.json",
        "--suite-report-out",
        "mix.json",
    ];
    let run = bench.run(&config, &args).expect(1, "full_fill");
    for text in [
        "5 orders at a time, seed 42 · 4 passed · 1 failed",
        "Not in the baseline (4)",
        "The baseline ran one order at a time",
    ] {
        assert!(run.stdout.contains(text), "{text} in {}", run.stdout);
    }
    let suite = &bench.json("mix.json")["suites"][0];
    assert_eq!(suite["mixed"], json!({"together": 5, "seed": 42}));
}

#[test]
fn a_test_profile_sets_the_orders_of_a_run() {
    let bench = Bench::new();
    let _oms = bench.oms(false);
    let mut config = bench.config(None);
    config["oms"] = json!({"preflight": true, "profile": {"symbols": "ACME", "suite": {
        "all": {"qty": "100", "price": "10.25", "reply_ms": "8000", "account": "ACC-7"}}}});
    let run = bench.run(&config, &["--suite-report-out", "now.json"]);
    run.expect(0, "");
    let results = &bench.json("now.json")["suites"][0]["results"];
    assert_eq!(results.as_array().unwrap().len(), 1);
    let order = results[0]["transcript"][0]["raw"].as_str().unwrap();
    assert!(order.contains("|1=ACC-7|"), "{order}");
}

#[test]
fn the_whole_suite_runs_and_one_failure_fails_it() {
    let bench = Bench::new();
    let _oms = bench.oms(true);
    bench
        .run(&bench.config(None), &["--suite-junit-out", "all.xml"])
        .expect(1, "81 passed · 1 failed · 0 inconclusive · 2 skipped");
    assert!(
        bench
            .text("all.xml")
            .contains("tests=\"84\" failures=\"1\"")
    );
}

#[test]
fn a_run_that_loses_a_session_is_cut_short_and_is_no_baseline() {
    let bench = Bench::new();
    let oms = bench.oms(false);
    oms.stop_after(Duration::from_secs(3));
    let args = [
        "--suite-report-out",
        "cut.json",
        "--suite-junit-out",
        "c.xml",
    ];
    bench
        .run(&bench.config(None), &args)
        .expect(2, "CUT SHORT: The");
    let suite = &bench.json("cut.json")["suites"][0];
    assert!(suite["halted"].is_string());
    let results = suite["results"].as_array().unwrap();
    assert_eq!(results.len(), 84);
    assert_eq!(results[83]["outcome"], "Skipped");
    assert!(bench.text("c.xml").contains("name=\"complete_run\"><error"));
    bench
        .run(&bench.config(None), &["--suite-baseline", "cut.json"])
        .expect(2, "The run was cut short");
}

#[test]
#[allow(clippy::too_many_lines)] // One table of refusals.
fn a_run_that_cannot_start_exits_with_2_and_writes_no_report() {
    let bench = Bench::new();
    let out = ["--suite-report-out", "out.json"];
    let good = bench.config(Some("full_fill"));
    let with = |path: &str, value: Value| {
        let mut config = good.clone();
        *config.pointer_mut(path).expect(path) = value;
        config
    };

    // The client connects, but no OMS answers its Logon.
    bench
        .run(&with("/connect_timeout_ms", json!(300)), &out)
        .expect(2, "not both active after 300 ms");
    // Nothing listens at the client address.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    bench
        .run(&with("/client/address", json!(closed.to_string())), &out)
        .expect(2, "The suite did not run.");

    for (config, text) in [
        (with("/oms", json!({"symbol": "A"})), "missing field"),
        (with("/oms/side", json!("")), "missing field `side`"),
        (with("/oms/qty", json!(7)), "multiple of 10"),
        (with("/oms/only", json!("no_such")), "unknown variant"),
        (with("/venue", json!("No such")), "No saved profile"),
        (with("/venue", good["client"].clone()), "same session"),
        (with("/venue", json!("OMS inbound")), "same session"),
        (with("/venue/sender", json!("OMS")), "different CompIDs"),
    ] {
        bench.run(&config, &out).expect(2, text);
    }
    for (path, key) in [("", "onyl"), ("/oms", "onyl"), ("/client", "role")] {
        let mut config = good.clone();
        config.pointer_mut(path).unwrap()[key] = json!("x");
        bench.run(&config, &out).expect(2, "unknown field");
    }
    for (profile, text) in [
        (json!("UAT"), "There is no test profile"),
        (json!({"symbols": "ACME", "suit": {}}), "unknown setting"),
        (json!({"suite": {"all": {"quantity": "1"}}}), "quantity"),
    ] {
        let mut config = good.clone();
        config["oms"]["profile"] = profile;
        bench.run(&config, &out).expect(2, text);
    }
    let mut config = good.clone();
    config["oms"]["client"] = json!(1);
    bench.run(&config, &out).expect(2, "beside \"oms\"");

    std::fs::write(bench.path("other.json"), "{}").unwrap();
    for (args, text) in [
        (&["--suite-baseline", "none.json"][..], "No such file"),
        (&["--suite-baseline", "other.json"], "not a FIXTester suite"),
        (&["--suite-report-out", "suite.json"], "another file"),
        (
            &["--suite-report-out", "a", "--suite-junit-out", "./a"],
            "another file",
        ),
        (&["--suite-report-out", "no/dir.json"], "Cannot write"),
        (&["--suite-report-out", "."], "not a regular file"),
        (&["--suite-junit-out", "/dev/null"], "not a regular file"),
        (&["--suite-junit-out", "--suite-strict"], "requires a path"),
        (&["--suite-baseline", ""], "requires a path"),
        (&["--suite-report"], "Usage"),
        (&["--web"], "Choose one mode"),
    ] {
        bench.run(&good, args).expect(2, text);
    }
    // No run left a report or a temporary file.
    let mut names: Vec<_> = std::fs::read_dir(bench.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["data", "other.json", "suite.json"]);
}
