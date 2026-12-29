//! Sockets and clock for [`Run`], and the report of a whole run.
use super::run::{Act, Seqs, parse};
use super::{Config, Options, Outcome, Run, Scenario, Side, masked};
use crate::counterparty::{Area, Direction, Hit, Lab, Problem, Severity, input};
use crate::dialect::Dialect;
use crate::model::MESSAGE_MAX;
use crate::store::SavedProfile;
use crate::{Result, invalid};
use fixreagent::{ConnectionId, Event, EventId, EventKind, Flow, RecordedMessage, Recording};
use serde::Serialize;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(5);
/// The pause between the parts of a split message.
const PART_PAUSE: Duration = Duration::from_millis(2);
/// The messages that one scenario can exchange.
const LINES_MAX: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub sent: bool,
    pub ms: u64,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioResult {
    pub scenario: Scenario,
    pub title: &'static str,
    pub group: &'static str,
    pub reference: &'static str,
    pub expected: &'static str,
    pub outcome: Outcome,
    pub reaction: String,
    pub reason: String,
    pub notes: Vec<String>,
    pub transcript: Vec<Line>,
}

impl ScenarioResult {
    fn pending(scenario: Scenario) -> Self {
        let spec = scenario.spec();
        Self {
            scenario,
            title: spec.title,
            group: spec.group,
            reference: spec.reference,
            expected: spec.expect,
            outcome: Outcome::Skipped,
            reaction: String::new(),
            reason: String::new(),
            notes: Vec::new(),
            transcript: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub profile: String,
    pub version: &'static str,
    pub side: Side,
    pub results: Vec<ScenarioResult>,
}

impl Report {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn summary(&self) -> String {
        format!(
            "Session faults · {} passed · {} failed · {} inconclusive · {} skipped",
            self.count(Outcome::Pass),
            self.count(Outcome::Fail),
            self.count(Outcome::Inconclusive),
            self.count(Outcome::Skipped),
        )
    }
}

pub(crate) struct Output {
    pub report: Report,
    pub recording: Recording,
    pub problems: Vec<Problem>,
}

/// The evidence of the whole run. Each connection is its own session, so the sequence checks of
/// FIXReagent never join two connections.
struct Capture {
    start: Instant,
    profile: i64,
    dialect: Dialect,
    connection: u64,
    recording: Recording,
}

impl Capture {
    fn ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn record(&mut self, ms: u64, kind: EventKind) -> u64 {
        let id = self.recording.events.len() as u64 + 1;
        let header = &mut self.recording.header;
        header.end_ms = header.end_ms.max(ms);
        self.recording.events.push(Event {
            id: EventId(id),
            session: format!("fault/{}/{}", self.profile, self.connection),
            connection: ConnectionId(self.connection),
            elapsed_ms: self.recording.header.end_ms,
            kind,
        });
        id
    }

    fn message(&mut self, ms: u64, flow: Flow, bytes: Vec<u8>) -> u64 {
        let mut message = RecordedMessage::wire(flow, bytes);
        message.utc_ms = i64::try_from(crate::model::now().0).ok();
        self.record(ms, EventKind::Message(message))
    }
}

/// What reached the socket since the last read.
enum Input {
    Frame(Vec<u8>),
    /// Bytes without a FIX frame boundary.
    Garbled(Vec<u8>),
    Closed,
}

struct Link {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl Link {
    fn new(stream: TcpStream) -> Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(TICK))?;
        stream.set_write_timeout(Some(Duration::from_millis(750)))?;
        Ok(Self {
            stream,
            pending: Vec::new(),
        })
    }

    /// False when the peer no longer takes data. A read then shows how the connection ended.
    fn write(&mut self, chunks: &[Vec<u8>]) -> bool {
        for (index, chunk) in chunks.iter().enumerate() {
            if index > 0 {
                std::thread::sleep(PART_PAUSE);
            }
            if self.stream.write_all(chunk).is_err() {
                return false;
            }
        }
        true
    }

    /// Reads all that is there. Waits one tick when there is nothing.
    fn read(&mut self) -> Vec<Input> {
        let mut found = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            let ended = match self.stream.read(&mut buffer) {
                Ok(0) => true,
                Ok(n) => {
                    self.pending.extend_from_slice(&buffer[..n]);
                    false
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return found;
                }
                Err(_) => true,
            };
            while !self.pending.is_empty() {
                match fix_codec::frame(&self.pending, MESSAGE_MAX) {
                    Ok(Some(n)) => found.push(Input::Frame(self.pending.drain(..n).collect())),
                    Ok(None) => break,
                    Err(_) => {
                        found.push(Input::Garbled(std::mem::take(&mut self.pending)));
                        return found;
                    }
                }
            }
            if ended {
                found.push(Input::Closed);
            }
            if ended || found.len() > LINES_MAX {
                return found;
            }
        }
    }
}

/// Opens connections for either side.
struct Port<'a> {
    saved: &'a SavedProfile,
    listener: Option<TcpListener>,
    wait: Duration,
}

impl<'a> Port<'a> {
    fn open(saved: &'a SavedProfile, config: &Config, side: Side) -> Result<Self> {
        let (listener, wait) = match side {
            Side::Client => (None, config.reply_ms),
            Side::Venue => {
                let listener = TcpListener::bind(saved.profile.address).map_err(|e| {
                    invalid(format!("Cannot listen on {}: {e}", saved.profile.address))
                })?;
                listener.set_nonblocking(true)?;
                (Some(listener), config.connect_ms)
            }
        };
        Ok(Self {
            saved,
            listener,
            wait: Duration::from_millis(wait),
        })
    }

    /// The next connection, or why there is none.
    fn next(&self, lab: &Lab) -> std::result::Result<Link, String> {
        let since = Instant::now();
        let address = self.saved.profile.address;
        loop {
            if lab.stopped() {
                return Err("Stopped by the operator.".into());
            }
            let found = match &self.listener {
                Some(listener) => listener.accept().map(|(stream, _)| stream),
                None => TcpStream::connect_timeout(
                    &address,
                    self.wait.clamp(TICK, Duration::from_secs(3)),
                ),
            };
            match found.map_err(crate::Error::from).and_then(Link::new) {
                Ok(link) => return Ok(link),
                Err(error) if since.elapsed() >= self.wait => {
                    return Err(match self.listener {
                        Some(_) => format!(
                            "The peer did not connect to {address} within {} ms.",
                            self.wait.as_millis()
                        ),
                        None => format!("Cannot connect to {address}: {error}"),
                    });
                }
                Err(_) => std::thread::sleep(TICK * 4),
            }
        }
    }
}

/// Runs the scenarios in order. The sequence numbers continue from one to the next, because the
/// peer keeps its own numbers across connections.
pub(crate) fn run_all(
    lab: &Lab,
    saved: &SavedProfile,
    config: &Config,
    options: &Options,
    scenarios: &[Scenario],
) -> Result<Output> {
    let port = Port::open(saved, config, options.side)?;
    let mut recording = input::empty(saved);
    recording.header.policy.reply_ms = options.reply_ms;
    let mut capture = Capture {
        start: Instant::now(),
        profile: saved.id,
        dialect: saved.profile.dialect(),
        connection: 0,
        recording,
    };
    let mut report = Report {
        profile: saved.profile.name.clone(),
        version: options.version.begin_string(),
        side: options.side,
        results: Vec::with_capacity(scenarios.len()),
    };
    let mut problems = Vec::new();
    let mut seqs = Seqs {
        out: options.first_seq,
        peer: 1,
    };
    let mut halted: Option<String> = None;
    for (index, &scenario) in scenarios.iter().enumerate() {
        let mut result = ScenarioResult::pending(scenario);
        if let Some(reason) = &halted {
            result.reason.clone_from(reason);
        } else if let Some(reason) = scenario.skipped(options) {
            result.reason = reason.into();
        } else {
            lab.progress(&format!(
                "Session faults · {}/{} · {}",
                index + 1,
                scenarios.len(),
                result.title
            ));
            let mut run = Run::new(options, scenario, seqs);
            let mut trace = Trace::new(&mut capture);
            let stopped = drive(lab, &port, &mut run, &mut trace);
            let ids = trace.ids;
            result.transcript = trace.lines;
            seqs = run.seqs();
            let verdict = run.verdict();
            result.outcome = verdict.outcome;
            result.reason = verdict.reason;
            result.reaction = verdict.reaction;
            result.notes = verdict.notes;
            if let Some(reason) = stopped {
                halted = Some(format!("Not run. {reason}"));
            }
            problems.extend(problem(&result, &ids));
        }
        report.results.push(result);
    }
    Ok(Output {
        report,
        recording: capture.recording,
        problems,
    })
}

/// The evidence of one scenario, as it grows.
struct Trace<'a> {
    capture: &'a mut Capture,
    start: u64,
    ids: Vec<u64>,
    lines: Vec<Line>,
}

impl<'a> Trace<'a> {
    fn new(capture: &'a mut Capture) -> Self {
        Self {
            start: capture.ms(),
            capture,
            ids: Vec::new(),
            lines: Vec::new(),
        }
    }

    fn message(&mut self, ms: u64, flow: Flow, bytes: Vec<u8>) {
        self.lines
            .push(line(flow != Flow::Received, ms - self.start, &bytes));
        self.ids.push(self.capture.message(ms, flow, bytes));
    }

    fn open(&mut self) -> u64 {
        self.capture.connection += 1;
        let ms = self.capture.ms();
        self.capture.record(ms, EventKind::Open);
        ms
    }

    fn close(&mut self, ms: u64, text: &str) {
        self.lines.push(note(ms - self.start, text));
        self.capture.record(ms, EventKind::Close);
    }

    /// Records what the socket gave and tells the interpreter.
    fn receive(&mut self, run: &mut Run<'_>, now: u64, input: Input) {
        match input {
            Input::Frame(bytes) => {
                let msg = parse(self.capture.dialect, &bytes);
                self.message(now, Flow::Received, bytes);
                match msg {
                    Some(msg) => run.received(now, &msg),
                    None => run.garbled(),
                }
            }
            Input::Garbled(bytes) => {
                self.lines.push(line(false, now - self.start, &bytes));
                let message = input::received(bytes, "Invalid frame");
                let id = self.capture.record(now, EventKind::Message(message));
                self.ids.push(id);
                run.garbled();
            }
            Input::Closed => {
                self.close(now, "Peer closed the connection");
                run.closed(now);
            }
        }
    }
}

/// Runs one scenario to its end. Returns why the next one cannot run.
fn drive(lab: &Lab, port: &Port, run: &mut Run<'_>, trace: &mut Trace<'_>) -> Option<String> {
    let mut link: Option<Link> = None;
    loop {
        // Take the time before the read: a message that arrived before a deadline then counts.
        let now = trace.capture.ms();
        if lab.stopped() {
            run.no_connection("Stopped by the operator.");
            return Some("Stopped by the operator.".into());
        }
        if trace.lines.len() > LINES_MAX {
            run.no_connection("Too many messages.");
        }
        for input in link.as_mut().map_or_else(Vec::new, Link::read) {
            if matches!(input, Input::Closed) {
                link = None;
            }
            trace.receive(run, now, input);
        }
        for act in run.poll(now) {
            match act {
                Act::Send { chunks, frames } => {
                    let Some(open) = &mut link else { continue };
                    let flow = if open.write(&chunks) {
                        Flow::Sent
                    } else {
                        Flow::Unconfirmed
                    };
                    for frame in frames {
                        trace.message(trace.capture.ms(), flow, frame);
                    }
                }
                Act::Close => {
                    if link.take().is_some() {
                        trace.close(trace.capture.ms(), "FIXTester closed the connection");
                    }
                }
            }
        }
        if run.done() {
            if link.take().is_some() {
                trace.close(trace.capture.ms(), "FIXTester closed the connection");
            }
            return None;
        }
        if run.wants_connection() && link.is_none() {
            match port.next(lab) {
                Ok(open) => {
                    link = Some(open);
                    run.connected(trace.open());
                }
                Err(reason) => {
                    run.no_connection(&reason);
                    return Some(reason);
                }
            }
        }
    }
}

fn line(sent: bool, ms: u64, bytes: &[u8]) -> Line {
    Line {
        sent,
        ms,
        raw: masked(bytes),
    }
}

fn note(ms: u64, text: &str) -> Line {
    Line {
        sent: text.starts_with("FIXTester"),
        ms,
        raw: format!("({text})"),
    }
}

/// A failed or unproven scenario as a card in Problems.
fn problem(result: &ScenarioResult, ids: &[u64]) -> Option<Problem> {
    let (severity, word) = match result.outcome {
        Outcome::Fail => (Severity::MustFix, "failed"),
        Outcome::Inconclusive => (Severity::CouldNotCheck, "inconclusive"),
        Outcome::Pass | Outcome::Skipped => return None,
    };
    let slug = serde_json::to_value(result.scenario).ok()?;
    let observed = if result.reaction.is_empty() {
        result.reason.clone()
    } else {
        format!("Reaction: {}", result.reaction)
    };
    if ids.is_empty() {
        return None;
    }
    Some(Problem {
        severity,
        fix_first: false,
        area: Area::Scenario,
        direction: Direction::Received,
        rule: format!("fault.{}", slug.as_str()?),
        tag: None,
        kind: String::new(),
        message: "Session fault".into(),
        public: false,
        title: format!("Session fault · {} · {word}", result.title),
        what: result.reason.clone(),
        why: format!(
            "A peer that handles this fault in another way can lose messages or drop a session in production. Rule: {}.",
            result.reference
        ),
        fix: "Compare the messages below with the expected reaction. Check the session settings of the peer.".into(),
        expected: result.expected.into(),
        hits: ids
            .iter()
            .map(|&id| Hit {
                id,
                observed: observed.clone(),
            })
            .collect(),
    })
}
