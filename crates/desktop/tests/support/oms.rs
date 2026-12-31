use super::*;
use fixtester_desktop::counterparty::oms::{Config, Outcome, Scenario, ScenarioResult};
use fixtester_desktop::counterparty::{Command, Direction, Severity, Source, import};
use fixtester_desktop::load::LoadCoordinator;
use fixtester_desktop::model::execution::automation::{Response, Rule, Settings};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Lab {
    store: Store,
    sessions: Sessions,
    client: SavedProfile,
    venue: SavedProfile,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

impl Lab {
    fn start(drop_fill: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let inbound = reserve();
        let client_profile = profile(
            Role::Initiator,
            Version::Fix44,
            inbound.local_addr().unwrap(),
            1,
        );
        let venue_address = reserve().local_addr().unwrap();
        let (_, mut store, client) = setup(dir.path(), client_profile);
        let venue_profile = profile(Role::Acceptor, Version::Fix44, venue_address, 2);
        let venue = SavedProfile {
            id: store.save_profile(None, &venue_profile).unwrap(),
            profile: venue_profile,
        };
        let mut sessions = Sessions::default();
        sessions.start(&store, client.clone()).unwrap();
        sessions.start(&store, venue.clone()).unwrap();
        let mut client_wire = connect(&sessions, &client, Some(&inbound));
        handshake(&sessions, client.id, &mut client_wire, 1, 1, false);
        let mut venue_wire = connect(&sessions, &venue, None);
        handshake(&sessions, venue.id, &mut venue_wire, 1, 1, false);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::spawn(move || wire::relay(client_wire, venue_wire, drop_fill, &flag));
        Self {
            store,
            sessions,
            client,
            venue,
            stop,
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn config(&self, only: Option<Scenario>) -> Config {
        Config {
            client: self.client.id,
            venue: self.venue.id,
            symbol: "ACME".into(),
            side: "1".into(),
            qty: 100,
            price: "10.25".into(),
            extra: "1=ACC-1;100=XNAS".into(),
            reply_ms: 3_000,
            only,
            ..Config::default()
        }
    }

    /// The faulty scenarios also need the instruments that the relay refuses.
    fn faulty(&self) -> Config {
        let skip: Vec<_> = Scenario::ALL
            .into_iter()
            .filter(|s| !s.is_faulty())
            .map(|s| {
                (
                    serde_json::to_value(s).unwrap(),
                    serde_json::json!({"skip": "valid"}),
                )
            })
            .map(|(name, layer)| (name.as_str().unwrap().to_owned(), layer))
            .collect();
        let scenarios: serde_json::Map<_, _> = skip.into_iter().collect();
        Config {
            profile: Some(serde_json::json!({"symbols": "ACME", "suite": {
                "system": {"normal": "ACME", "restricted": "BLOCKED", "unknown": "BLOCKED"},
                "scenarios": scenarios}})),
            ..self.config(None)
        }
    }

    fn run(
        &self,
        only: Option<Scenario>,
    ) -> Arc<fixtester_desktop::counterparty::oms::SuiteReport> {
        self.command(Command::Suite(self.config(only)));
        self.store.lab.suite().expect("suite report")
    }

    fn command(&self, command: Command) {
        let load = LoadCoordinator::default();
        self.store
            .counterparty(&self.sessions, &load, command)
            .unwrap();
        let start = Instant::now();
        while self.store.lab.status().busy {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "Suite timed out."
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The rules of the problems that need a fix, from the published results.
    fn must_fix(&self) -> Vec<String> {
        let report = self.store.lab.report().expect("results");
        let problems = report.problems.iter();
        problems
            .filter(|p| p.severity == Severity::MustFix)
            .map(|p| p.rule.clone())
            .collect()
    }

    fn dma_history(&self) {
        self.command(Command::DmaHistory {
            client: self.client.id,
            venue: self.venue.id,
        });
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn oms_suite_over_tcp_passes_a_relay_and_catches_a_dropped_fill() {
    let lab = Lab::start(false);
    let mut config = lab.config(None);
    config.profile = Some(serde_json::json!({"symbols": "ACME", "suite": {"groups": {
        "client_fault": {"skip": "own test"}, "venue_fault": {"skip": "own test"}}}}));
    lab.command(Command::Suite(config));
    let mut report = lab
        .store
        .lab
        .suite()
        .expect("suite report")
        .as_ref()
        .clone();
    assert_eq!(report.results.len(), Scenario::ALL.len());
    let (faulty, valid) = report
        .results
        .into_iter()
        .partition(|r| r.scenario.is_faulty());
    let faulty: Vec<ScenarioResult> = faulty;
    assert!(faulty.iter().all(|r| r.outcome == Outcome::Skipped));
    report.results = valid;
    for result in &report.results {
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{:?}: {}",
            result.scenario,
            result.reason
        );
        assert!(
            result.transcript.iter().any(|l| l.sent),
            "{:?}",
            result.scenario
        );
        assert!(
            result.transcript.iter().any(|l| !l.sent),
            "{:?}",
            result.scenario
        );
    }
    let order = &report.results[0].transcript[0].raw;
    assert!(
        order.contains("|35=D|") && order.contains("|1=ACC-1|") && order.contains("|100=XNAS|"),
        "{order}"
    );
    // The same run fills Problems, and saved history of both legs gives the same verdict.
    let results = lab.store.lab.report().expect("results");
    assert_eq!(results.source, Source::OmsSuite);
    assert_eq!(lab.must_fix(), Vec::<String>::new());
    lab.dma_history();
    let results = lab.store.lab.report().expect("results");
    assert_eq!(results.source, Source::DmaHistory);
    assert_eq!(lab.must_fix(), Vec::<String>::new());
    // The session fields of the two legs differ, and that is no change by the OMS.
    let changed = results
        .problems
        .iter()
        .find(|p| p.rule == "dma.changed_tag");
    assert!(changed.is_none(), "{:?}", changed.map(|p| &p.hits));
    let saved = lab
        .store
        .lab
        .save(lab.store.lab.status().generation)
        .unwrap();
    let events = import(&saved, fixreagent::Version::Fix44).unwrap().events;
    assert_eq!(events.len(), results.rows.len());
    drop(lab);

    let faulty = Lab::start(true);
    let report = faulty.run(Some(Scenario::FullFill));
    assert_eq!(report.results.len(), 1);
    let result = &report.results[0];
    assert_eq!(result.outcome, Outcome::Fail);
    assert!(
        result.reason.starts_with("No ExecutionReport Full fill"),
        "{}",
        result.reason
    );
    assert!(faulty.must_fix().contains(&"oms.full_fill".to_owned()));
    faulty.dma_history();
    assert!(
        faulty
            .must_fix()
            .contains(&"dma.unrelayed_reply".to_owned())
    );
}

#[test]
fn faulty_scenarios_over_tcp_pass_an_oms_that_refuses_and_are_no_problems_of_it() {
    let lab = Lab::start(false);
    lab.command(Command::Suite(lab.faulty()));
    let report = lab.store.lab.suite().expect("suite report");
    let result = |scenario| {
        let mut results = report.results.iter();
        results.find(|r| r.scenario == scenario).unwrap()
    };
    for scenario in Scenario::ALL.into_iter().filter(|s| s.is_faulty()) {
        let result = result(scenario);
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{scenario:?}: {}",
            result.reason
        );
    }
    // The flag and each fault are on the wire, with a valid checksum and length.
    let sent = |scenario, parts: [&str; 2]| {
        let mut lines = result(scenario).transcript.iter().filter(|l| l.sent);
        lines.any(|l| parts.iter().all(|part| l.raw.contains(part)))
    };
    for (scenario, parts) in [
        (Scenario::ResentNewOrder, ["|35=D|", "|97=Y|"]),
        (Scenario::ResentKnownOrder, ["|35=D|", "|97=Y|"]),
        (Scenario::RepeatedFillPossResend, ["|35=8|", "|97=Y|"]),
        (Scenario::ZeroQuantity, ["|35=D|", "|38=0|"]),
        (Scenario::OffTickPrice, ["|35=D|", "|44=10.255|"]),
        (Scenario::UnknownOrdType, ["|35=D|", "|40=Z|"]),
    ] {
        assert!(sent(scenario, parts), "{scenario:?}: {parts:?}");
    }
    // The wrong messages are FIXTester's own, also after a new analysis of the recording.
    let failed_cases = || {
        let results = lab.store.lab.report().expect("results");
        let cases = results.cases.iter();
        cases
            .filter(|c| c.outcome == fixreagent::Outcome::Fail)
            .count()
    };
    let sent_problems = || {
        let results = lab.store.lab.report().expect("results");
        let problems = results.problems.iter();
        let sent = problems.filter(|p| p.direction == Direction::Sent);
        sent.map(|p| p.rule.clone()).collect::<Vec<_>>()
    };
    assert_eq!(lab.must_fix(), Vec::<String>::new());
    assert_eq!(sent_problems(), Vec::<String>::new());
    assert_eq!(failed_cases(), 0);
    lab.command(Command::Replay {
        generation: lab.store.lab.status().generation,
        custom_tags: None,
    });
    let results = lab.store.lab.report().expect("results");
    assert_eq!(results.source, Source::Replay);
    assert_eq!(lab.must_fix(), Vec::<String>::new());
    assert_eq!(sent_problems(), Vec::<String>::new());
    assert_eq!(failed_cases(), 0);
}

#[test]
fn oms_check_setup_sends_explicit_client_id_on_fix44() {
    let lab = Lab::start(false);
    let mut config = lab.config(Some(Scenario::NewAck));
    config.preflight = true;
    config.extra = "109=CLIENT;9001=DESK".into();
    lab.command(Command::Suite(config));
    let report = lab.store.lab.suite().unwrap();
    let result = &report.results[0];
    assert_eq!(result.outcome, Outcome::Pass, "{}", result.reason);
    let order = &result.transcript[0].raw;
    assert!(order.contains("|109=CLIENT|"), "{order}");
    assert!(order.contains("|9001=DESK|"), "{order}");
    let analysis = lab.store.lab.report().unwrap();
    assert_eq!(analysis.custom_tags, "9001");
    assert!(
        analysis
            .problems
            .iter()
            .any(|p| p.tag == Some(109) && p.rule == "field.version")
    );
}

#[test]
fn setup_uses_one_lot_and_only_validates_the_selected_scenario() {
    let lab = Lab::start(false);
    let mut config = lab.config(None);
    config.qty = 5;
    config.preflight = true;
    config.together = Some(0);
    config.profile = Some(serde_json::json!({
        "additional_tags":"109=CLIENT",
        "suite":{
            "system":{"lot":"5","legs":"unfinished","allowed":"109, D:109"},
            "scenarios":{"cancel":{"venue_tags":"unfinished"}}
        }
    }));
    let preview = |cfg: &Config| cfg.clone().setup_preview(&lab.client, &lab.venue);
    let order = preview(&config).unwrap();
    assert!(
        order.contains("|38=5|") && order.contains("|109=CLIENT|"),
        "{order}"
    );
    assert!(order.contains("Already defined"));
    let mut other = config.clone();
    other.only = Some(Scenario::Cancel);
    assert!(
        preview(&other)
            .unwrap_err()
            .to_string()
            .contains("Venue tags")
    );
    other = config.clone();
    other.qty = 4;
    assert!(
        preview(&other)
            .unwrap_err()
            .to_string()
            .contains("whole lots")
    );
    other = config.clone();
    other.profile.as_mut().unwrap()["suite"]["system"]["allowed"] = "9001, 0".into();
    let error = preview(&other).unwrap_err().to_string();
    assert!(
        error.contains("Allowed tags and values · entry 2"),
        "{error}"
    );
    lab.command(Command::Suite(config));
    let report = lab.store.lab.suite().unwrap();
    assert_eq!(
        report.results[0].outcome,
        Outcome::Pass,
        "{}",
        report.summary()
    );
    let analysis = lab.store.lab.report().unwrap();
    assert_eq!(analysis.custom_tags, "D:109");
    assert!(
        analysis
            .problems
            .iter()
            .any(|p| p.tag == Some(109) && p.kind == "D" && p.severity == Severity::Note)
    );
    lab.command(Command::Replay {
        generation: lab.store.lab.status().generation,
        custom_tags: Some(String::new()),
    });
    let strict = lab.store.lab.report().unwrap();
    assert!(
        strict
            .problems
            .iter()
            .any(|p| p.tag == Some(109) && p.kind == "D" && p.severity == Severity::MustFix)
    );
}

#[test]
fn oms_suite_over_tcp_uses_a_saved_profile_and_can_stop_after_one_order() {
    use fixtester_desktop::load::{LoadGlobals, globals};
    let lab = Lab::start(false);
    let group = LoadGlobals::from_json(
        r#"{"label":"UAT","suite":{
            "system":{"normal":"55=ACME;48=US0378331005;22=4","tifs":"0,3"},
            "all":{"qty":"100","price":"10.25","account":"ACC-1","trader":"TR-1",
                "client_tags":"9001=DESK","venue_tags":"8:9100=VENUE",
                "venue_expect":"9001=(same)","client_expect":"9100=(same)"},
            "groups":{"client_fault":{"skip":"own test"},"venue_fault":{"skip":"own test"}},
            "scenarios":{"full_fill":{"account":"ACC-2"},"trade_bust":{"skip":"no busts"}}}}"#,
    )
    .unwrap();
    globals::save_group(&lab.store, group, true).unwrap();
    let config = |preflight| Config {
        client: lab.client.id,
        venue: lab.venue.id,
        profile: Some("UAT".into()),
        preflight,
        ..Config::default()
    };

    lab.command(Command::Suite(config(true)));
    let report = lab.store.lab.suite().unwrap();
    assert_eq!(report.results.len(), 1);
    assert!(report.preflight);
    assert_eq!(
        report.results[0].outcome,
        Outcome::Pass,
        "{}",
        report.summary()
    );
    let sent = report.results[0].transcript.iter().filter(|l| l.sent);
    assert_eq!(sent.filter(|l| l.raw.contains("|35=D|")).count(), 1);

    lab.command(Command::Suite(config(false)));
    let report = lab.store.lab.suite().unwrap();
    for result in &report.results {
        let skipped = [
            Scenario::FokFill,
            Scenario::FokKill,
            Scenario::GtcOrder,
            Scenario::GtdOrder,
            Scenario::TradeBust,
        ]
        .iter()
        .any(|scenario| result.scenario == *scenario)
            || result.scenario.is_faulty();
        let expected = if skipped {
            Outcome::Skipped
        } else {
            Outcome::Pass
        };
        assert_eq!(
            result.outcome, expected,
            "{:?}: {}",
            result.scenario, result.reason
        );
        assert!(result.differences.is_empty(), "{:?}", result.differences);
    }
    let first = |scenario| {
        let result = report.results.iter().find(|r| r.scenario == scenario);
        result.unwrap().transcript[0].raw.clone()
    };
    for (scenario, account) in [
        (Scenario::NewAck, "|1=ACC-1|"),
        (Scenario::FullFill, "|1=ACC-2|"),
    ] {
        let order = first(scenario);
        for part in [account, "|48=US0378331005|", "|448=TR-1|", "|9001=DESK|"] {
            assert!(order.contains(part), "{part} in {order}");
        }
    }
    // The dictionary check knows the custom tags of the profile.
    assert_eq!(lab.must_fix(), Vec::<String>::new());
}

#[test]
fn oms_suite_over_tcp_runs_several_orders_at_the_same_time() {
    let lab = Lab::start(false);
    let mixed = |only, together, seed| {
        lab.command(Command::Suite(Config {
            together: Some(together),
            seed,
            ..lab.config(only)
        }));
        lab.store.lab.suite().unwrap()
    };
    let report = mixed(None, 6, Some(7));
    assert!(
        report
            .summary()
            .starts_with("OMS regression · 6 orders at a time, seed 7 · 82 passed · 0 failed"),
        "{}",
        report.summary()
    );
    // The results keep the order of the list, so two runs compare line by line.
    let listed: Vec<_> = report.results.iter().map(|r| r.scenario).collect();
    assert_eq!(listed, Scenario::ALL);
    for result in &report.results {
        if result.scenario.is_faulty() {
            // The summary counts it, and some of them send no order or two.
            continue;
        }
        assert_eq!(result.outcome, Outcome::Pass, "{}", result.reason);
        // Each result has the messages of its own order only.
        let orders = result
            .transcript
            .iter()
            .filter(|l| l.sent && (l.raw.contains("|35=D|") || l.raw.contains("|35=AB|")));
        assert_eq!(orders.count(), 1, "{:?}", result.scenario);
    }
    assert_eq!(lab.must_fix(), Vec::<String>::new());

    let report = mixed(Some(Scenario::PartialFills), 4, None);
    let copies: Vec<_> = report.results.iter().map(|r| r.copy).collect();
    assert_eq!(copies, [1, 2, 3, 4]);
    assert_eq!(report.count(Outcome::Pass), 4, "{}", report.summary());
    drop(lab);

    let faulty = Lab::start(true);
    faulty.command(Command::Suite(Config {
        together: Some(3),
        seed: Some(1),
        ..faulty.config(Some(Scenario::FullFill))
    }));
    let report = faulty.store.lab.suite().unwrap();
    assert_eq!(report.count(Outcome::Pass), 2, "{}", report.summary());
    let failed = report.results.iter().find(|r| r.outcome == Outcome::Fail);
    let reason = &failed.unwrap().reason;
    for part in [
        "No ExecutionReport Full fill",
        "seed 1",
        "At the same time: the order for",
    ] {
        assert!(reason.contains(part), "{part} in {reason}");
    }
}

#[test]
fn oms_suite_refuses_unsafe_session_choices() {
    let lab = Lab::start(false);
    let load = LoadCoordinator::default();
    let free = r#"{"suite":{"system":{"normal":"ACME"},"all":{"qty":"100","price":"10.25",
        "venue_expect":"D:38=(any)"}}}"#;
    for (together, seed, profile, text) in [
        (Some(11), None, None, "1 to 10 orders"),
        (Some(0), None, None, "1 to 10 orders"),
        (None, Some(7), None, "A seed needs 2 or more orders"),
        (Some(2), None, Some(free), "need the client's OrderQty (38)"),
    ] {
        let config = Config {
            together,
            seed,
            profile: profile.map(|text| serde_json::from_str(text).unwrap()),
            ..lab.config(None)
        };
        let result = lab
            .store
            .counterparty(&lab.sessions, &load, Command::Suite(config));
        let error = result.unwrap_err().to_string();
        assert!(error.contains(text), "{error}");
    }
    let mut same = lab.config(None);
    same.venue = same.client;
    let error = lab
        .store
        .counterparty(&lab.sessions, &load, Command::Suite(same))
        .unwrap_err();
    assert!(
        error.to_string().contains("two different sessions"),
        "{error}"
    );

    let mut swapped = lab.config(None);
    std::mem::swap(&mut swapped.client, &mut swapped.venue);
    let error = lab
        .store
        .counterparty(&lab.sessions, &load, Command::Suite(swapped))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("initiator session for the client leg"),
        "{error}"
    );

    let mut lab = lab;
    let venue = lab.venue.clone();
    lab.sessions.force_stop(venue.id);
    wait(|| !lab.sessions.is_running(venue.id));
    let settings = Settings {
        enabled: true,
        rules: [
            Rule {
                response: Response::Acknowledge,
                ..Rule::default()
            },
            Rule::default(),
            Rule::default(),
        ],
    };
    lab.sessions
        .start_with_automation(&lab.store, venue, &settings)
        .unwrap();
    let error = lab
        .store
        .counterparty(&lab.sessions, &load, Command::Suite(lab.config(None)))
        .unwrap_err();
    assert!(
        error.to_string().contains("without execution automation"),
        "{error}"
    );
}
