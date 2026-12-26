use super::*;
use fixtester_desktop::counterparty::oms::{Config, Outcome, Scenario};
use fixtester_desktop::counterparty::{Command, Severity, Source, import};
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
    let report = lab.run(None);
    assert_eq!(report.results.len(), Scenario::ALL.len());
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
fn oms_suite_refuses_unsafe_session_choices() {
    let lab = Lab::start(false);
    let load = LoadCoordinator::default();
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
