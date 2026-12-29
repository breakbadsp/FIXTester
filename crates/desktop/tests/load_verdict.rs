#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The load run verdict as a CI user sees it: the `--load-config` exit code, the report
//! files, and the saved status of an aborted or stopped run.

use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use fixtester_desktop::engine::Engine;
use fixtester_desktop::load::{
    BenchmarkReport, FastBrokerConfig, InjectionMode, LoadConfig, ScheduleKind, SlaTargets,
};
use fixtester_desktop::store::Store;

/// A short loopback run: 20 orders in 0.2 s, every order filled, warmup off, no SLA limit.
fn short_run(pair: &fixtester_desktop::store::LoopbackPair) -> LoadConfig {
    LoadConfig {
        name: "CLI verdict".into(),
        initiator_profile_ids: vec![pair.initiator_id],
        acceptor_profile_ids: vec![pair.acceptor_id],
        schedule: ScheduleKind::CountInDuration {
            count: 20,
            duration_secs: 0.2,
        },
        warmup_secs: 0.0,
        drain_timeout_secs: 2.0,
        sla: SlaTargets::default(),
        ..LoadConfig::default()
    }
}

/// Runs `fixtester --load-config` on a fresh data directory with one loopback pair.
fn run_cli(edit: impl FnOnce(&mut LoadConfig), report: &str) -> (Output, Option<Vec<u8>>) {
    let dir = tempfile::tempdir().unwrap();
    let pair = Store::open(&dir.path().join("fixtester.sqlite3"))
        .unwrap()
        .create_loopback_pair()
        .unwrap();
    let mut config = short_run(&pair);
    edit(&mut config);
    let config_path = dir.path().join("load.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let report_path = dir.path().join(report);
    let output = Command::new(env!("CARGO_BIN_EXE_fixtester"))
        .arg("--data-dir")
        .arg(dir.path())
        .arg("--load-config")
        .arg(&config_path)
        .arg("--load-report-out")
        .arg(&report_path)
        .output()
        .unwrap();
    (output, std::fs::read(&report_path).ok())
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn cli_exits_zero_when_every_sla_check_passes_and_writes_the_html_report() {
    let (output, report) = run_cli(
        |c| {
            c.sla.max_p99_ack_us = Some(2_000_000);
            c.sla.max_unacked = Some(0);
        },
        "report.html",
    );
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let html = String::from_utf8(report.unwrap()).unwrap();
    assert!(html.contains("CLI verdict") && html.contains("End-to-end p99 Ack Latency"));
}

#[test]
fn cli_exits_nonzero_when_a_measured_result_misses_its_sla_limit_and_writes_the_json_report() {
    let (output, report) = run_cli(|c| c.sla.max_p99_ack_us = Some(1), "report.json");
    assert!(!output.status.success());
    assert!(stderr(&output).contains("Benchmark status: SLA Failed"));
    let json: serde_json::Value = serde_json::from_slice(&report.unwrap()).unwrap();
    assert_eq!(json["status"], "SLA Failed");
    assert_eq!(json["sla_passed"], false);
}

#[test]
fn cli_exits_nonzero_when_a_p99_limit_has_no_measured_samples_and_writes_the_csv_report() {
    // Every order goes out during warmup, so the p99 limit has nothing to check.
    let (output, report) = run_cli(
        |c| {
            c.warmup_secs = 30.0;
            c.sla.max_p99_ack_us = Some(2_000_000);
        },
        "report.csv",
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(stderr(&output).contains("Benchmark status: SLA Failed"));
    assert!(stdout(&output).contains("FAIL End-to-end p99 Ack Latency · No samples"));
    let csv = String::from_utf8(report.unwrap()).unwrap();
    assert!(csv.contains("# Status,SLA Failed\n"), "{csv}");
    assert!(
        csv.contains("End-to-end p99 Ack Latency,<= 2.00 s,No samples,false\n"),
        "{csv}"
    );
}

#[test]
fn cli_exits_nonzero_when_a_ladder_step_fails_its_sla_limit() {
    // One open order blocks the closed loop, so step 2 sends nothing and misses Min Rate.
    let (output, _) = run_cli(
        |c| {
            c.schedule = ScheduleKind::StepLadder {
                start_rate: 5,
                end_rate: 10,
                step_rate: 5,
                step_secs: 0.2,
                drain_secs: 0.0,
                stop_at_first_fail: false,
            };
            c.injection = InjectionMode::ClosedLoop { max_inflight: 1 };
            c.broker = FastBrokerConfig {
                partial_fills: 0,
                full_fill_remainder: false,
                ..FastBrokerConfig::default()
            };
            c.drain_timeout_secs = 0.1;
            c.sla.min_sustained_rate_pct = Some(90.0);
        },
        "report.json",
    );
    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(stderr(&output).contains("Benchmark status: SLA Failed"));
    assert!(
        stdout(&output).contains("FAIL Every Capacity Ladder step · Step 2 FAIL"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn cli_rejects_an_invalid_config_with_the_validation_message() {
    let (output, report) = run_cli(
        |c| {
            c.schedule = ScheduleKind::CountInDuration {
                count: 0,
                duration_secs: 1.0,
            }
        },
        "report.html",
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Order count must be > 0"),
        "{}",
        stderr(&output)
    );
    assert!(report.is_none());
}

fn wait_for_report(engine: &Engine, after: impl Fn(&Engine)) -> BenchmarkReport {
    let deadline = Instant::now() + Duration::from_secs(8);
    while engine.load_status().orders_sent == 0 {
        assert!(Instant::now() < deadline, "no order sent");
        thread::sleep(Duration::from_millis(5));
    }
    after(engine);
    loop {
        let status = engine.load_status();
        if !status.running {
            return status.latest_report.expect("report");
        }
        assert!(Instant::now() < deadline, "run did not end");
        thread::sleep(Duration::from_millis(5));
    }
}

fn long_run(engine: &Engine) -> LoadConfig {
    let pair = engine.create_loopback_pair().unwrap();
    LoadConfig {
        schedule: ScheduleKind::TargetRate {
            rate_per_sec: 50,
            duration_secs: 30.0,
        },
        ..short_run(&pair)
    }
}

fn open(dir: &Path) -> Engine {
    Engine::open(&dir.join("fixtester.sqlite3")).unwrap()
}

#[test]
fn an_aborted_run_is_saved_and_shown_as_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.start_load_test(long_run(&engine)).unwrap();
    let report = wait_for_report(&engine, |e| e.stop_load_test(true));
    assert_eq!(report.status, "Aborted");
    assert_eq!(engine.load_status().phase, "Aborted");
    let saved = engine.load_reports().unwrap();
    assert_eq!(saved[0].status, "Aborted");
    engine.shutdown();
}

#[test]
fn a_stopped_run_drains_and_is_judged_on_the_orders_it_sent() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.start_load_test(long_run(&engine)).unwrap();
    let report = wait_for_report(&engine, |e| e.stop_load_test(false));
    assert_ne!(report.status, "Aborted");
    assert_eq!(report.funnel.unacked_or_orphan, 0);
    assert_eq!(report.funnel.full_fills, report.funnel.orders_sent);
    assert_eq!(engine.load_status().phase, "Complete");
    engine.shutdown();
}

/// `line` is `<UTC time> <level> <area>: <message>`.
fn is_log_line(line: &str, level: &str, area: &str, message: &str) -> bool {
    let Some((time, rest)) = line.split_once(' ') else {
        return false;
    };
    time.len() == "2026-12-23T18:00:00.000000Z".len()
        && time.as_bytes()[10] == b'T'
        && time.ends_with('Z')
        && rest.trim_start() == format!("{level} {area}: {message}")
}

#[test]
fn a_load_run_logs_lines_with_a_time_a_level_and_an_area() {
    let (output, report) = run_cli(|_| {}, "report.json");
    let log = stderr(&output);
    assert!(output.status.success(), "{log}");
    // The same 20 acknowledgements can have a latency warning on a busy host.
    let report: serde_json::Value = serde_json::from_slice(&report.unwrap()).unwrap();
    let expected = if report["warnings"].as_array().unwrap().is_empty() {
        "Passed"
    } else {
        "Completed with Warnings"
    };
    assert_eq!(report["status"], expected);
    let finished =
        format!("Load test finished: {expected}, 20 orders sent, 20 acknowledged, 0 rejected");
    for message in ["Load test starting (1 initiators, 1 acceptors)", &finished] {
        assert!(
            log.lines()
                .any(|line| is_log_line(line, "INFO", "fixtester::load", message)),
            "no log line for {message:?} in:\n{log}"
        );
    }
}
