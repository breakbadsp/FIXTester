//! Live TCP driver, session manager, liveness probes, canary check, and report types
//! for the OMS Negative, Garbage & Fuzzing suite.

use super::{Category, Options, Outcome, TestCase, WireMode, format_wire_safe};
use crate::counterparty::oms::Msg;
use crate::counterparty::session_faults::{Side, masked};
use crate::counterparty::{Area, Direction, Hit, Lab, Problem, Severity, input};
use crate::dialect::Dialect;
use crate::model::MESSAGE_MAX;
use crate::store::SavedProfile;
use crate::transport::sync::parse_expected_seq_text;
use crate::{Result, invalid};
use fix_codec::{UtcMillis, write_utc_timestamp};
use fix_dict::Version;
use fixreagent::{ConnectionId, Event, EventId, EventKind, Flow, RecordedMessage, Recording};
use serde::Serialize;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(5);
const PART_PAUSE: Duration = Duration::from_millis(2);
const REACTION_CAP_MS: u64 = 250;
const RESENDS_MAX: usize = 5;
const LINES_MAX: usize = 256;
const LINE_TRUNCATE_AT: usize = 2048;

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub sent: bool,
    pub ms: u64,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub index: usize,
    pub id: String,
    pub category: Category,
    pub title: String,
    pub detail: String,
    pub msg_type: String,
    pub disruptive: bool,
    pub random_case: Option<usize>,
    pub outcome: Outcome,
    pub reaction: String,
    pub reason: String,
    pub probe_passed: Option<bool>,
    pub wire_sent: String,
    pub transcript: Vec<Line>,
}

impl CaseResult {
    fn from_case(case: &TestCase) -> Self {
        Self {
            index: case.index,
            id: case.id.clone(),
            category: case.category,
            title: case.title.clone(),
            detail: case.detail.clone(),
            msg_type: case.msg_type.clone(),
            disruptive: case.disruptive,
            random_case: case.random_case,
            outcome: Outcome::Skipped,
            reaction: String::new(),
            reason: String::new(),
            probe_passed: None,
            wire_sent: String::new(),
            transcript: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthSummary {
    pub probes_run: usize,
    pub probes_passed: usize,
    pub reconnects: usize,
    pub canary_status: String,
    pub oms_survived: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub profile: String,
    pub version: &'static str,
    pub side: Side,
    pub seed: u64,
    pub health: HealthSummary,
    pub results: Vec<CaseResult>,
}

impl Report {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn summary(&self) -> String {
        let verdict = if self.health.oms_survived {
            "OMS survived"
        } else {
            "OMS FAILED"
        };
        format!(
            "Negative & fuzz · {verdict} · {} passed · {} warnings · {} failed · {} skipped",
            self.count(Outcome::Pass),
            self.count(Outcome::Warning),
            self.count(Outcome::Fail),
            self.count(Outcome::Skipped),
        )
    }
}

pub(crate) struct Output {
    pub report: Report,
    pub recording: Recording,
    pub problems: Vec<Problem>,
}

/// Materializes a [`TestCase`] into one or more raw wire byte chunks.
///
/// For [`WireMode::Framed`], standard header tags (`35`, `49`, `56`, `34`, `52`) are populated
/// first and then adjusted by `header_overrides`:
/// - `(tag, None)` omits that header tag completely.
/// - The first `(tag, Some(val))` for a tag already in the header replaces its default value.
/// - Any subsequent `(tag, Some(val))` for the same tag appends a duplicate header tag.
/// - `(tag, Some(val))` for a tag not in the standard header appends it to the header.
///
/// All `(tag, value)` entries in `fields` and each entry in `raw_fragments` (terminated by SOH
/// `\x01`) are then appended and wrapped in `8=<version>\x019=<len>\x01<body>10=<sum:03>\x01`.
///
/// For [`WireMode::RawChunks`], chunks are returned verbatim (substituting `{{SEQ}}` and
/// `{{TIME}}` only if those exact ASCII markers appear).
pub(crate) fn materialize_case(
    options: &Options,
    case: &TestCase,
    seq: u64,
    utc_ms: u64,
) -> Vec<Vec<u8>> {
    match &case.wire {
        WireMode::RawChunks { chunks, .. } => chunks
            .iter()
            .map(|chunk| substitute_chunk(chunk, seq, utc_ms))
            .collect(),
        WireMode::Framed {
            msg_type,
            fields,
            header_overrides,
            raw_fragments,
            ..
        } => {
            let header = build_header(options, msg_type, seq, utc_ms, header_overrides);
            let mut body = Vec::with_capacity(256);
            for (tag, val) in &header {
                write_field(&mut body, *tag, val);
            }
            for (tag, val) in fields {
                write_field(&mut body, *tag, val);
            }
            for frag in raw_fragments {
                body.extend_from_slice(frag.as_bytes());
                body.push(0x01);
            }
            vec![envelope(options.version.begin_string(), &body)]
        }
    }
}

fn build_header(
    options: &Options,
    msg_type: &str,
    seq: u64,
    utc_ms: u64,
    overrides: &[(u32, Option<String>)],
) -> Vec<(u32, String)> {
    let mut header = vec![
        (35, msg_type.to_owned()),
        (49, options.sender.clone()),
        (56, options.target.clone()),
        (34, seq.to_string()),
        (52, stamp(utc_ms)),
    ];
    let mut replaced = Vec::new();
    for (tag, value) in overrides {
        match value {
            None => header.retain(|(t, _)| t != tag),
            Some(val) => {
                if !replaced.contains(tag)
                    && let Some(slot) = header.iter_mut().find(|(t, _)| t == tag)
                {
                    slot.1.clone_from(val);
                    replaced.push(*tag);
                } else {
                    header.push((*tag, val.clone()));
                }
            }
        }
    }
    header
}

fn build_framed_msg(
    options: &Options,
    msg_type: &str,
    seq: u64,
    utc_ms: u64,
    fields: &[(u32, String)],
) -> Vec<u8> {
    let header = build_header(options, msg_type, seq, utc_ms, &[]);
    let mut body = Vec::with_capacity(192);
    for (tag, val) in &header {
        write_field(&mut body, *tag, val);
    }
    for (tag, val) in fields {
        write_field(&mut body, *tag, val);
    }
    envelope(options.version.begin_string(), &body)
}

fn write_field(out: &mut Vec<u8>, tag: u32, val: &str) {
    let tag_s = tag.to_string();
    out.extend_from_slice(tag_s.as_bytes());
    out.push(b'=');
    out.extend_from_slice(val.as_bytes());
    out.push(0x01);
}

fn envelope(begin: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!("8={begin}\x019={}\x01", body.len()).into_bytes();
    bytes.extend_from_slice(body);
    let sum = bytes.iter().copied().fold(0_u8, u8::wrapping_add);
    bytes.extend_from_slice(format!("10={sum:03}\x01").as_bytes());
    bytes
}

fn stamp(utc_ms: u64) -> String {
    let mut buffer = [0; 21];
    String::from_utf8_lossy(write_utc_timestamp(UtcMillis(utc_ms), &mut buffer)).into_owned()
}

fn substitute_chunk(chunk: &[u8], seq: u64, utc_ms: u64) -> Vec<u8> {
    let has_seq = chunk.windows(7).any(|w| w == b"{{SEQ}}");
    let has_time = chunk.windows(8).any(|w| w == b"{{TIME}}");
    if !has_seq && !has_time {
        return chunk.to_vec();
    }
    let seq_s = seq.to_string();
    let time_s = stamp(utc_ms);
    let mut out = Vec::with_capacity(chunk.len() + 32);
    let mut i = 0;
    while i < chunk.len() {
        if chunk[i..].starts_with(b"{{SEQ}}") {
            out.extend_from_slice(seq_s.as_bytes());
            i += 7;
        } else if chunk[i..].starts_with(b"{{TIME}}") {
            out.extend_from_slice(time_s.as_bytes());
            i += 8;
        } else {
            out.push(chunk[i]);
            i += 1;
        }
    }
    out
}

/// Runs the negative/fuzz test plan against the configured OMS profile.
pub(crate) fn run_all(
    lab: &Lab,
    saved: &SavedProfile,
    options: &Options,
    cases: &[TestCase],
) -> Result<Output> {
    let port = Port::open(saved, options)?;
    let mut recording = input::empty(saved);
    recording.header.policy.reply_ms = options.reply_ms;
    let capture = Capture {
        start: Instant::now(),
        profile: saved.id,
        dialect: saved.profile.dialect(),
        connection: 0,
        recording,
    };
    let mut driver = Driver::new(port, options, capture);

    lab.progress("Negative & fuzz · Connecting & verifying OMS liveness…");
    let mut init_trace = CaseTrace::new(driver.capture.ms());
    if let Err(err) = driver.connect_and_logon(lab, &mut init_trace) {
        return Err(invalid(format!("OMS not reachable before testing: {err}")));
    }
    if let Err(err) = driver.probe_with_recovery(lab, &mut init_trace, false) {
        driver.close_link(&mut init_trace, "Closing after initial probe failure");
        return Err(invalid(format!(
            "OMS failed initial liveness probe before testing: {}",
            err.message()
        )));
    }

    let (results, mut problems) = driver.execute_cases(lab, cases);
    if let Some(problem) = driver.run_canary(lab) {
        problems.push(problem);
    }
    driver.graceful_shutdown(lab);

    let report = Report {
        profile: saved.profile.name.clone(),
        version: options.version.begin_string(),
        side: options.side,
        seed: options.seed,
        health: driver.health,
        results,
    };
    Ok(Output {
        report,
        recording: driver.capture.recording,
        problems,
    })
}

fn initial_canary_status(options: &Options) -> String {
    if !options.canary_order {
        "Disabled".into()
    } else if options.side == Side::Venue {
        "Skipped (Venue side)".into()
    } else {
        "Pending".into()
    }
}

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
            session: format!("fuzz/{}/{}", self.profile, self.connection),
            connection: ConnectionId(self.connection),
            elapsed_ms: self.recording.header.end_ms,
            kind,
        });
        id
    }

    fn open(&mut self) -> u64 {
        self.connection += 1;
        let ms = self.ms();
        self.record(ms, EventKind::Open);
        ms
    }

    fn close(&mut self) -> u64 {
        let ms = self.ms();
        self.record(ms, EventKind::Close);
        ms
    }

    fn message(&mut self, ms: u64, flow: Flow, bytes: Vec<u8>) -> u64 {
        let mut msg = RecordedMessage::wire(flow, bytes);
        msg.utc_ms = i64::try_from(crate::model::now().0).ok();
        self.record(ms, EventKind::Message(msg))
    }

    fn garbled(&mut self, ms: u64, bytes: Vec<u8>) -> u64 {
        let msg = input::received(bytes, "Invalid frame");
        self.record(ms, EventKind::Message(msg))
    }
}

struct CaseTrace {
    start: u64,
    lines: Vec<Line>,
    ids: Vec<u64>,
}

impl CaseTrace {
    fn new(start: u64) -> Self {
        Self {
            start,
            lines: Vec::new(),
            ids: Vec::new(),
        }
    }

    fn push_line(&mut self, sent: bool, ms: u64, bytes: &[u8]) {
        if self.lines.len() < LINES_MAX {
            let raw = if bytes.len() > LINE_TRUNCATE_AT {
                format_wire_safe(bytes)
            } else {
                masked(bytes)
            };
            self.lines.push(Line {
                sent,
                ms: ms.saturating_sub(self.start),
                raw,
            });
        }
    }

    fn push_note(&mut self, sent: bool, ms: u64, text: &str) {
        if self.lines.len() < LINES_MAX {
            self.lines.push(Line {
                sent,
                ms: ms.saturating_sub(self.start),
                raw: format!("({text})"),
            });
        }
    }
}

enum Input {
    Frame(Vec<u8>),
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

struct Port<'a> {
    saved: &'a SavedProfile,
    listener: Option<TcpListener>,
    wait: Duration,
}

impl<'a> Port<'a> {
    fn open(saved: &'a SavedProfile, options: &Options) -> Result<Self> {
        let (listener, wait) = match options.side {
            Side::Client => (None, options.reply_ms),
            Side::Venue => {
                let listener = TcpListener::bind(saved.profile.address).map_err(|e| {
                    invalid(format!("Cannot listen on {}: {e}", saved.profile.address))
                })?;
                listener.set_nonblocking(true)?;
                (Some(listener), options.connect_ms)
            }
        };
        Ok(Self {
            saved,
            listener,
            wait: Duration::from_millis(wait),
        })
    }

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
                            "Peer did not connect to {address} within {} ms.",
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

fn parse(dialect: Dialect, bytes: &[u8]) -> Option<Msg> {
    Msg::parse(dialect, bytes).or_else(|| {
        let fields = String::from_utf8_lossy(bytes)
            .split_terminator('\x01')
            .map(|field| {
                let (tag, value) = field.split_once('=')?;
                Some((tag.parse().ok()?, value.to_owned()))
            })
            .collect::<Option<Vec<(u32, String)>>>()?;
        let kind = fields.iter().find(|(tag, _)| *tag == 35)?.1.clone();
        Some(Msg { kind, fields })
    })
}

enum LogonReply {
    Accepted,
    RetrySeq(u64),
    Failed(String),
}

enum ProbeOutcome {
    Alive,
    Disconnected(String),
    Timeout,
    Failed(String),
    Stopped,
}

enum ProbeErr {
    Stopped,
    Dead(String),
}

enum CanaryStep {
    Continue,
    Done(Option<Box<Problem>>),
}

impl ProbeErr {
    fn message(&self) -> &str {
        match self {
            Self::Stopped => "Stopped by the operator.",
            Self::Dead(msg) => msg,
        }
    }
}

#[derive(Default)]
struct Reaction {
    garbled: bool,
    session_reject: Option<String>,
    business_reject: Option<String>,
    order_reject: Option<String>,
    cancel_reject: Option<String>,
    accepted: Option<String>,
    other_app: Option<String>,
    logout: Option<String>,
    closed: bool,
}

struct Verdict {
    outcome: Outcome,
    reaction: String,
    reason: String,
    probe_passed: Option<bool>,
    just_probed: bool,
}

struct Driver<'a> {
    port: Port<'a>,
    options: &'a Options,
    capture: Capture,
    link: Option<Link>,
    out_seq: u64,
    probe_counter: u64,
    health: HealthSummary,
}

impl<'a> Driver<'a> {
    fn new(port: Port<'a>, options: &'a Options, capture: Capture) -> Self {
        Self {
            port,
            options,
            capture,
            link: None,
            out_seq: options.first_seq,
            probe_counter: 0,
            health: HealthSummary {
                probes_run: 0,
                probes_passed: 0,
                reconnects: 0,
                canary_status: initial_canary_status(options),
                oms_survived: true,
            },
        }
    }

    fn close_link(&mut self, trace: &mut CaseTrace, note: &str) {
        if self.link.take().is_some() {
            let ms = self.capture.close();
            trace.push_note(true, ms, note);
        }
    }

    fn record_sent(&mut self, trace: &mut CaseTrace, flow: Flow, bytes: Vec<u8>) {
        let ms = self.capture.ms();
        trace.push_line(true, ms, &bytes);
        let id = self.capture.message(ms, flow, bytes);
        trace.ids.push(id);
    }

    fn record_received(&mut self, trace: &mut CaseTrace, bytes: Vec<u8>) -> Option<Msg> {
        let ms = self.capture.ms();
        let parsed = parse(self.capture.dialect, &bytes);
        trace.push_line(false, ms, &bytes);
        let id = self.capture.message(ms, Flow::Received, bytes);
        trace.ids.push(id);
        parsed
    }

    fn record_garbled(&mut self, trace: &mut CaseTrace, bytes: Vec<u8>) {
        let ms = self.capture.ms();
        trace.push_line(false, ms, &bytes);
        let id = self.capture.garbled(ms, bytes);
        trace.ids.push(id);
    }

    fn send_framed(&mut self, trace: &mut CaseTrace, kind: &str, fields: &[(u32, String)]) -> bool {
        let utc_ms = crate::model::now().0;
        let bytes = build_framed_msg(self.options, kind, self.out_seq, utc_ms, fields);
        self.out_seq += 1;
        let ok = self
            .link
            .as_mut()
            .is_some_and(|link| link.write(std::slice::from_ref(&bytes)));
        let flow = if ok { Flow::Sent } else { Flow::Unconfirmed };
        self.record_sent(trace, flow, bytes);
        ok
    }

    fn build_logon(&self, seq: u64, utc_ms: u64, reset: bool, redact: bool) -> Vec<u8> {
        let mut fields = vec![
            (98, "0".to_owned()),
            (108, self.options.heartbeat.to_string()),
        ];
        if reset {
            fields.push((141, "Y".to_owned()));
        }
        if self.options.side == Side::Client
            && let Some((user, password)) = &self.options.credentials
        {
            fields.push((553, user.clone()));
            let pass = if redact {
                "****".to_owned()
            } else {
                password.0.clone()
            };
            fields.push((554, pass));
        }
        build_framed_msg(self.options, "A", seq, utc_ms, &fields)
    }

    fn send_logon(&mut self, trace: &mut CaseTrace, reset: bool) -> bool {
        let utc_ms = crate::model::now().0;
        let seq = self.out_seq;
        self.out_seq += 1;
        let wire = self.build_logon(seq, utc_ms, reset, false);
        let recorded = self.build_logon(seq, utc_ms, reset, true);
        let ok = self
            .link
            .as_mut()
            .is_some_and(|link| link.write(std::slice::from_ref(&wire)));
        let flow = if ok { Flow::Sent } else { Flow::Unconfirmed };
        self.record_sent(trace, flow, recorded);
        ok
    }

    fn send_heartbeat(&mut self, trace: &mut CaseTrace, msg: &Msg) {
        let fields: Vec<(u32, String)> = msg
            .get(112)
            .filter(|id| !id.is_empty())
            .map(|id| (112, id.to_owned()))
            .into_iter()
            .collect();
        let _ = self.send_framed(trace, "0", &fields);
    }

    fn send_gap_fill(&mut self, trace: &mut CaseTrace, msg: &Msg) {
        let Some(begin) = msg.get(7).and_then(|v| v.parse::<u64>().ok()) else {
            return;
        };
        if begin == 0 || begin >= self.out_seq {
            return;
        }
        let utc_ms = crate::model::now().0;
        let fields = vec![
            (43, "Y".to_owned()),
            (122, stamp(utc_ms)),
            (123, "Y".to_owned()),
            (36, self.out_seq.to_string()),
        ];
        let bytes = build_framed_msg(self.options, "4", begin, utc_ms, &fields);
        let ok = self
            .link
            .as_mut()
            .is_some_and(|link| link.write(std::slice::from_ref(&bytes)));
        let flow = if ok { Flow::Sent } else { Flow::Unconfirmed };
        self.record_sent(trace, flow, bytes);
    }

    fn connect_and_logon(
        &mut self,
        lab: &Lab,
        trace: &mut CaseTrace,
    ) -> std::result::Result<(), String> {
        let mut synced = false;
        loop {
            let link = self.port.next(lab)?;
            self.link = Some(link);
            let ms = self.capture.open();
            trace.push_note(true, ms, "TCP connected");
            if self.options.side == Side::Client && !self.send_logon(trace, false) {
                self.close_link(trace, "Write failed sending Logon");
                return Err("Write failed while sending Logon.".into());
            }
            match self.await_logon(lab, trace) {
                LogonReply::Accepted => return Ok(()),
                LogonReply::RetrySeq(expected) if !synced => {
                    synced = true;
                    self.out_seq = expected;
                    self.close_link(trace, &format!("Resyncing MsgSeqNum to {expected}"));
                }
                LogonReply::RetrySeq(expected) => {
                    self.close_link(trace, "Closing after repeated seq mismatch");
                    return Err(format!("Peer kept expecting MsgSeqNum {expected}."));
                }
                LogonReply::Failed(reason) => {
                    self.close_link(trace, "Closing after Logon failure");
                    return Err(reason);
                }
            }
        }
    }

    fn await_logon(&mut self, lab: &Lab, trace: &mut CaseTrace) -> LogonReply {
        let start = Instant::now();
        let deadline = Duration::from_millis(self.options.reply_ms);
        let mut resends = 0;
        while start.elapsed() < deadline {
            if lab.stopped() {
                return LogonReply::Failed("Stopped by the operator.".into());
            }
            let inputs = self.link.as_mut().map_or_else(Vec::new, Link::read);
            for item in inputs {
                if let Some(reply) = self.handle_logon_input(trace, item, &mut resends) {
                    return reply;
                }
            }
        }
        LogonReply::Failed("Timed out waiting for peer Logon (35=A).".into())
    }

    fn handle_logon_input(
        &mut self,
        trace: &mut CaseTrace,
        item: Input,
        resends: &mut usize,
    ) -> Option<LogonReply> {
        match item {
            Input::Garbled(bytes) => {
                self.record_garbled(trace, bytes);
                Some(LogonReply::Failed(
                    "Peer sent garbled bytes on Logon.".into(),
                ))
            }
            Input::Closed => {
                self.link = None;
                let ms = self.capture.close();
                trace.push_note(false, ms, "Peer closed connection");
                Some(LogonReply::Failed(
                    "Peer closed connection during Logon.".into(),
                ))
            }
            Input::Frame(bytes) => {
                let Some(msg) = self.record_received(trace, bytes) else {
                    return Some(LogonReply::Failed(
                        "Peer sent unparseable FIX on Logon.".into(),
                    ));
                };
                self.classify_logon_msg(trace, &msg, resends)
            }
        }
    }

    fn classify_logon_msg(
        &mut self,
        trace: &mut CaseTrace,
        msg: &Msg,
        resends: &mut usize,
    ) -> Option<LogonReply> {
        match msg.kind.as_str() {
            "A" => {
                if self.options.side == Side::Venue {
                    let reset = msg.get(141) == Some("Y");
                    if reset {
                        self.out_seq = 1;
                    }
                    if !self.send_logon(trace, reset) {
                        return Some(LogonReply::Failed("Write failed replying Logon.".into()));
                    }
                }
                Some(LogonReply::Accepted)
            }
            "5" => {
                let text = msg.get(58).unwrap_or_default();
                if let Some(expected) = parse_expected_seq_text(text).filter(|&n| n != self.out_seq)
                {
                    return Some(LogonReply::RetrySeq(expected));
                }
                let detail = if text.is_empty() {
                    String::new()
                } else {
                    format!(": {text}")
                };
                Some(LogonReply::Failed(format!(
                    "Peer refused Logon with Logout{detail}."
                )))
            }
            "1" => {
                self.send_heartbeat(trace, msg);
                None
            }
            "2" if *resends < RESENDS_MAX => {
                *resends += 1;
                self.send_gap_fill(trace, msg);
                None
            }
            _ => None,
        }
    }

    fn send_probe(&mut self, trace: &mut CaseTrace) -> Option<String> {
        self.probe_counter += 1;
        let req_id = format!("FUZZ-PROBE-{}", self.probe_counter);
        let ok = self.send_framed(trace, "1", &[(112, req_id.clone())]);
        ok.then_some(req_id)
    }

    fn send_and_wait_probe(&mut self, lab: &Lab, trace: &mut CaseTrace) -> ProbeOutcome {
        let Some(mut req_id) = self.send_probe(trace) else {
            return ProbeOutcome::Disconnected("Write failed sending TestRequest.".into());
        };
        let start = Instant::now();
        let deadline = Duration::from_millis(self.options.reply_ms);
        let mut resends = 0;
        while start.elapsed() < deadline {
            if lab.stopped() {
                return ProbeOutcome::Stopped;
            }
            let inputs = self.link.as_mut().map_or_else(Vec::new, Link::read);
            for item in inputs {
                if let Some(outcome) =
                    self.handle_probe_input(trace, item, &mut req_id, &mut resends)
                {
                    return outcome;
                }
            }
        }
        ProbeOutcome::Timeout
    }

    fn handle_probe_input(
        &mut self,
        trace: &mut CaseTrace,
        item: Input,
        req_id: &mut String,
        resends: &mut usize,
    ) -> Option<ProbeOutcome> {
        match item {
            Input::Garbled(bytes) => {
                self.record_garbled(trace, bytes);
                self.close_link(trace, "Closing after garbled probe reply");
                Some(ProbeOutcome::Failed(
                    "OMS returned garbled FIX during liveness probe.".into(),
                ))
            }
            Input::Closed => {
                self.link = None;
                let ms = self.capture.close();
                trace.push_note(false, ms, "Peer closed connection");
                Some(ProbeOutcome::Disconnected(
                    "Peer closed connection during liveness probe.".into(),
                ))
            }
            Input::Frame(bytes) => {
                let Some(msg) = self.record_received(trace, bytes) else {
                    self.close_link(trace, "Closing after unparseable probe reply");
                    return Some(ProbeOutcome::Failed(
                        "OMS returned unparseable FIX during liveness probe.".into(),
                    ));
                };
                self.classify_probe_msg(trace, &msg, req_id, resends)
            }
        }
    }

    fn classify_probe_msg(
        &mut self,
        trace: &mut CaseTrace,
        msg: &Msg,
        req_id: &mut String,
        resends: &mut usize,
    ) -> Option<ProbeOutcome> {
        match msg.kind.as_str() {
            "0" if msg.get(112) == Some(req_id.as_str()) => Some(ProbeOutcome::Alive),
            "1" => {
                self.send_heartbeat(trace, msg);
                None
            }
            "2" if *resends < RESENDS_MAX => {
                *resends += 1;
                self.send_gap_fill(trace, msg);
                if let Some(next_id) = self.send_probe(trace) {
                    *req_id = next_id;
                    None
                } else {
                    Some(ProbeOutcome::Disconnected(
                        "Write failed re-sending probe.".into(),
                    ))
                }
            }
            "5" => {
                let _ = self.send_framed(trace, "5", &[]);
                self.close_link(trace, "Closing after peer Logout during probe");
                Some(ProbeOutcome::Disconnected(
                    "Peer sent Logout during liveness probe.".into(),
                ))
            }
            _ => None,
        }
    }

    fn probe_with_recovery(
        &mut self,
        lab: &Lab,
        trace: &mut CaseTrace,
        reconnect_on_timeout: bool,
    ) -> std::result::Result<(), ProbeErr> {
        self.health.probes_run += 1;
        match self.send_and_wait_probe(lab, trace) {
            ProbeOutcome::Alive => {
                self.health.probes_passed += 1;
                Ok(())
            }
            ProbeOutcome::Stopped => Err(ProbeErr::Stopped),
            ProbeOutcome::Failed(why) => Err(ProbeErr::Dead(why)),
            ProbeOutcome::Timeout if !reconnect_on_timeout => Err(ProbeErr::Dead(
                "Liveness probe timed out (no Heartbeat reply).".into(),
            )),
            ProbeOutcome::Disconnected(_) | ProbeOutcome::Timeout => {
                self.close_link(trace, "Reconnecting for liveness recovery");
                self.health.reconnects += 1;
                self.connect_and_logon(lab, trace).map_err(|e| {
                    if lab.stopped() {
                        ProbeErr::Stopped
                    } else {
                        ProbeErr::Dead(format!("Reconnect failed: {e}"))
                    }
                })?;
                match self.send_and_wait_probe(lab, trace) {
                    ProbeOutcome::Alive => {
                        self.health.probes_passed += 1;
                        Ok(())
                    }
                    ProbeOutcome::Stopped => Err(ProbeErr::Stopped),
                    ProbeOutcome::Failed(why) | ProbeOutcome::Disconnected(why) => {
                        Err(ProbeErr::Dead(why))
                    }
                    ProbeOutcome::Timeout => Err(ProbeErr::Dead(
                        "Liveness probe timed out after reconnect.".into(),
                    )),
                }
            }
        }
    }

    fn execute_cases(&mut self, lab: &Lab, cases: &[TestCase]) -> (Vec<CaseResult>, Vec<Problem>) {
        let mut results = Vec::with_capacity(cases.len());
        let mut problems = Vec::new();
        let mut halted: Option<String> = None;

        for (idx, case) in cases.iter().enumerate() {
            if lab.stopped() && halted.is_none() {
                halted = Some("Stopped by the operator.".into());
            }
            if let Some(reason) = &halted {
                let mut skipped = CaseResult::from_case(case);
                skipped.reaction = "Skipped".into();
                skipped.reason.clone_from(reason);
                results.push(skipped);
                continue;
            }
            lab.progress(&format!(
                "Negative & fuzz · {}/{} · {}",
                idx + 1,
                cases.len(),
                case.title
            ));
            let is_last = idx + 1 == cases.len();
            let (result, problem) = self.run_single_case(lab, case, idx, is_last);
            if result.outcome == Outcome::Fail && self.options.stop_on_fail {
                halted = Some(format!("Halted after case #{} failed.", case.index));
            }
            if let Some(prob) = problem {
                problems.push(prob);
            }
            results.push(result);
            if !is_last && halted.is_none() && self.options.pace_ms > 0 {
                pace_sleep(lab, self.options.pace_ms);
            }
        }
        (results, problems)
    }

    fn run_single_case(
        &mut self,
        lab: &Lab,
        case: &TestCase,
        idx: usize,
        is_last: bool,
    ) -> (CaseResult, Option<Problem>) {
        let mut result = CaseResult::from_case(case);
        let mut trace = CaseTrace::new(self.capture.ms());

        if self.link.is_none() {
            self.health.reconnects += 1;
            if let Err(err) = self.connect_and_logon(lab, &mut trace) {
                result.transcript = trace.lines;
                if lab.stopped() {
                    result.outcome = Outcome::Skipped;
                    result.reaction = "Stopped".into();
                    result.reason = "Stopped by the operator.".into();
                    return (result, None);
                }
                self.health.oms_survived = false;
                result.outcome = Outcome::Fail;
                result.reaction = "Reconnect failed".into();
                result.reason = format!("OMS failed to reconnect before this case: {err}");
                result.probe_passed = Some(false);
                let prob = problem_for_case(&result, &trace.ids);
                return (result, prob);
            }
        }

        let (wire_sent, wrote) = self.send_case(case, &mut trace);
        result.wire_sent = wire_sent;

        let mut reaction = self.observe_reaction(lab, &mut trace);
        if !wrote && !reaction.closed && reaction.logout.is_none() {
            self.close_link(&mut trace, "Closing after write failure");
            reaction.closed = true;
        }
        let mut verdict = self.classify_reaction(lab, case, &mut trace, &reaction);
        let probe_due = (idx + 1).is_multiple_of(self.options.probe_every) || is_last;

        if probe_due && !verdict.just_probed && verdict.outcome != Outcome::Fail && !lab.stopped() {
            self.apply_periodic_probe(lab, case, &mut trace, &mut verdict);
        }

        result.outcome = verdict.outcome;
        result.reaction = verdict.reaction;
        result.reason = verdict.reason;
        result.probe_passed = verdict.probe_passed;
        result.transcript = trace.lines;
        let prob = problem_for_case(&result, &trace.ids);
        (result, prob)
    }

    fn send_case(&mut self, case: &TestCase, trace: &mut CaseTrace) -> (String, bool) {
        let utc_ms = crate::model::now().0;
        let chunks = materialize_case(self.options, case, self.out_seq, utc_ms);
        let advance_seq = match &case.wire {
            WireMode::Framed { advance_seq, .. } | WireMode::RawChunks { advance_seq, .. } => {
                *advance_seq
            }
        };
        if advance_seq {
            self.out_seq += 1;
        }
        let combined: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let preview = format_wire_safe(&combined);
        let wrote = self.link.as_mut().is_some_and(|link| link.write(&chunks));
        let flow = if wrote { Flow::Sent } else { Flow::Unconfirmed };
        self.record_sent(trace, flow, combined);
        (preview, wrote)
    }

    fn observe_reaction(&mut self, lab: &Lab, trace: &mut CaseTrace) -> Reaction {
        let mut reaction = Reaction::default();
        let window = Duration::from_millis(self.options.reply_ms.min(REACTION_CAP_MS));
        let start = Instant::now();
        let mut resends = 0;

        while start.elapsed() < window && self.link.is_some() {
            if lab.stopped() {
                break;
            }
            let inputs = self.link.as_mut().map_or_else(Vec::new, Link::read);
            for item in inputs {
                if self.consume_reaction_input(trace, item, &mut reaction, &mut resends) {
                    return reaction;
                }
            }
        }
        reaction
    }

    fn consume_reaction_input(
        &mut self,
        trace: &mut CaseTrace,
        item: Input,
        reaction: &mut Reaction,
        resends: &mut usize,
    ) -> bool {
        match item {
            Input::Garbled(bytes) => {
                self.record_garbled(trace, bytes);
                self.close_link(trace, "Closing after garbled reply");
                reaction.garbled = true;
                true
            }
            Input::Closed => {
                self.link = None;
                let ms = self.capture.close();
                trace.push_note(false, ms, "Peer closed connection");
                reaction.closed = true;
                true
            }
            Input::Frame(bytes) => {
                let Some(msg) = self.record_received(trace, bytes) else {
                    self.close_link(trace, "Closing after unparseable reply");
                    reaction.garbled = true;
                    return true;
                };
                self.consume_reaction_msg(trace, &msg, reaction, resends)
            }
        }
    }

    fn consume_reaction_msg(
        &mut self,
        trace: &mut CaseTrace,
        msg: &Msg,
        reaction: &mut Reaction,
        resends: &mut usize,
    ) -> bool {
        match msg.kind.as_str() {
            "1" => {
                self.send_heartbeat(trace, msg);
                false
            }
            "2" if *resends < RESENDS_MAX => {
                *resends += 1;
                self.send_gap_fill(trace, msg);
                false
            }
            "0" | "2" | "4" => false,
            "5" => {
                reaction.logout = Some(msg.get(58).unwrap_or_default().to_owned());
                let _ = self.send_framed(trace, "5", &[]);
                self.close_link(trace, "Closing after peer Logout");
                reaction.closed = true;
                true
            }
            "3" => {
                reaction.session_reject = Some(describe_reject(msg, 373));
                true
            }
            "j" => {
                reaction.business_reject = Some(describe_reject(msg, 380));
                true
            }
            "9" => {
                reaction.cancel_reject = Some(describe_reject(msg, 102));
                true
            }
            "8" => classify_exec_report(msg, reaction),
            other => {
                reaction.other_app = Some(format!("35={other}"));
                false
            }
        }
    }

    fn classify_reaction(
        &mut self,
        lab: &Lab,
        case: &TestCase,
        trace: &mut CaseTrace,
        reaction: &Reaction,
    ) -> Verdict {
        if reaction.garbled {
            self.health.oms_survived = false;
            return Verdict {
                outcome: Outcome::Fail,
                reaction: "Garbled reply".into(),
                reason: "OMS returned garbled FIX bytes.".into(),
                probe_passed: None,
                just_probed: false,
            };
        }
        if reaction.closed || reaction.logout.is_some() {
            if lab.stopped() {
                return Verdict {
                    outcome: Outcome::Skipped,
                    reaction: "Stopped".into(),
                    reason: "Stopped by the operator.".into(),
                    probe_passed: None,
                    just_probed: true,
                };
            }
            return self.recover_after_disconnect(lab, trace, reaction.logout.is_some());
        }
        if let Some(detail) = &reaction.session_reject {
            return pass_verdict(
                "Session Reject (35=3)",
                format!("OMS rejected cleanly ({detail})."),
            );
        }
        if let Some(detail) = &reaction.business_reject {
            return pass_verdict(
                "Business Reject (35=j)",
                format!("OMS rejected cleanly ({detail})."),
            );
        }
        if let Some(detail) = &reaction.order_reject {
            return pass_verdict(
                "Order Reject (35=8 150=8)",
                format!("OMS rejected order ({detail})."),
            );
        }
        if let Some(detail) = &reaction.cancel_reject {
            return pass_verdict(
                "Cancel Reject (35=9)",
                format!("OMS rejected cancel/replace ({detail})."),
            );
        }
        if let Some(detail) = &reaction.accepted {
            let outcome = if case.flag_if_accepted {
                Outcome::Warning
            } else {
                Outcome::Pass
            };
            let reason = if case.flag_if_accepted {
                "OMS accepted an invalid message instead of rejecting it.".into()
            } else {
                "OMS processed the message and remained responsive.".into()
            };
            return Verdict {
                outcome,
                reaction: format!("Accepted ({detail})"),
                reason,
                probe_passed: None,
                just_probed: false,
            };
        }
        if let Some(other) = &reaction.other_app {
            return pass_verdict(&format!("Replied ({other})"), "OMS replied cleanly.".into());
        }
        pass_verdict("Ignored / no reply", "Ignored safely.".into())
    }

    fn recover_after_disconnect(
        &mut self,
        lab: &Lab,
        trace: &mut CaseTrace,
        was_logout: bool,
    ) -> Verdict {
        self.health.reconnects += 1;
        let recovered = self
            .connect_and_logon(lab, trace)
            .map_err(|e| {
                if lab.stopped() {
                    ProbeErr::Stopped
                } else {
                    ProbeErr::Dead(e)
                }
            })
            .and_then(|()| self.probe_with_recovery(lab, trace, false));
        match recovered {
            Ok(()) => Verdict {
                outcome: Outcome::Pass,
                reaction: if was_logout {
                    "Logout cleanly (reconnected)".into()
                } else {
                    "Disconnected cleanly (reconnected)".into()
                },
                reason: "Peer closed/logged out cleanly and passed liveness probe on reconnect."
                    .into(),
                probe_passed: Some(true),
                just_probed: true,
            },
            Err(ProbeErr::Stopped) => Verdict {
                outcome: Outcome::Skipped,
                reaction: "Stopped".into(),
                reason: "Stopped by the operator.".into(),
                probe_passed: None,
                just_probed: true,
            },
            Err(ProbeErr::Dead(err)) => {
                self.health.oms_survived = false;
                Verdict {
                    outcome: Outcome::Fail,
                    reaction: "Failed to recover".into(),
                    reason: format!("OMS failed to recover after this case: {err}"),
                    probe_passed: Some(false),
                    just_probed: true,
                }
            }
        }
    }

    fn apply_periodic_probe(
        &mut self,
        lab: &Lab,
        case: &TestCase,
        trace: &mut CaseTrace,
        verdict: &mut Verdict,
    ) {
        match self.probe_with_recovery(lab, trace, case.disruptive) {
            Ok(()) => {
                verdict.probe_passed = Some(true);
            }
            Err(ProbeErr::Stopped) => {}
            Err(ProbeErr::Dead(err)) => {
                self.health.oms_survived = false;
                verdict.outcome = Outcome::Fail;
                verdict.reaction = "Liveness probe failed".into();
                verdict.reason = format!("OMS failed liveness probe after this case: {err}");
                verdict.probe_passed = Some(false);
            }
        }
    }

    fn run_canary(&mut self, lab: &Lab) -> Option<Problem> {
        if !self.options.canary_order || self.options.side == Side::Venue {
            return None;
        }
        if !self.health.oms_survived {
            self.health.canary_status = "Skipped (OMS already failed)".into();
            return None;
        }
        if lab.stopped() {
            self.health.canary_status = "Skipped (Stopped)".into();
            return None;
        }
        lab.progress("Negative & fuzz · Sending final Canary valid order…");
        let mut trace = CaseTrace::new(self.capture.ms());
        if self.link.is_none() {
            self.health.reconnects += 1;
            if let Err(err) = self.connect_and_logon(lab, &mut trace) {
                if lab.stopped() {
                    self.health.canary_status = "Skipped (Stopped)".into();
                    return None;
                }
                return Some(self.fail_canary(&trace.ids, &format!("Reconnect failed: {err}")));
            }
        }
        let fields = canary_order_fields(self.options, crate::model::now().0);
        if !self.send_framed(&mut trace, "D", &fields) {
            self.close_link(&mut trace, "Closing after canary write failure");
            return Some(self.fail_canary(&trace.ids, "Write failed sending canary order."));
        }
        self.observe_canary(lab, &mut trace)
    }

    fn observe_canary(&mut self, lab: &Lab, trace: &mut CaseTrace) -> Option<Problem> {
        let start = Instant::now();
        let deadline = Duration::from_millis(self.options.reply_ms);
        let mut resends = 0;
        while start.elapsed() < deadline && self.link.is_some() {
            if lab.stopped() {
                self.health.canary_status = "Skipped (Stopped)".into();
                return None;
            }
            let inputs = self.link.as_mut().map_or_else(Vec::new, Link::read);
            for item in inputs {
                if let CanaryStep::Done(problem) =
                    self.handle_canary_input(lab, trace, item, &mut resends)
                {
                    return problem.map(|p| *p);
                }
            }
        }
        match self.probe_with_recovery(lab, trace, false) {
            Ok(()) => {
                self.health.canary_status =
                    "Alive (no order ack within deadline, Heartbeat OK)".into();
                None
            }
            Err(ProbeErr::Stopped) => {
                self.health.canary_status = "Skipped (Stopped)".into();
                None
            }
            Err(ProbeErr::Dead(err)) => Some(self.fail_canary(
                &trace.ids,
                &format!("No order reply and probe failed: {err}"),
            )),
        }
    }

    fn handle_canary_input(
        &mut self,
        lab: &Lab,
        trace: &mut CaseTrace,
        item: Input,
        resends: &mut usize,
    ) -> CanaryStep {
        match item {
            Input::Garbled(bytes) => {
                self.record_garbled(trace, bytes);
                self.close_link(trace, "Closing after garbled canary reply");
                CanaryStep::Done(Some(Box::new(
                    self.fail_canary(&trace.ids, "OMS returned garbled FIX to canary order."),
                )))
            }
            Input::Closed => {
                self.link = None;
                let ms = self.capture.close();
                trace.push_note(false, ms, "Peer closed connection");
                CanaryStep::Done(self.recover_canary_disconnect(lab, trace).map(Box::new))
            }
            Input::Frame(bytes) => {
                let Some(msg) = self.record_received(trace, bytes) else {
                    self.close_link(trace, "Closing after unparseable canary reply");
                    return CanaryStep::Done(Some(Box::new(self.fail_canary(
                        &trace.ids,
                        "OMS returned unparseable FIX to canary order.",
                    ))));
                };
                self.classify_canary_msg(lab, trace, &msg, resends)
            }
        }
    }

    fn classify_canary_msg(
        &mut self,
        lab: &Lab,
        trace: &mut CaseTrace,
        msg: &Msg,
        resends: &mut usize,
    ) -> CanaryStep {
        match msg.kind.as_str() {
            "8" => {
                self.health.canary_status = "Passed (OMS replied 35=8)".into();
                CanaryStep::Done(None)
            }
            "j" | "3" => {
                self.health.canary_status = format!(
                    "Alive (OMS rejected canary with 35={}, session responsive)",
                    msg.kind
                );
                CanaryStep::Done(None)
            }
            "1" => {
                self.send_heartbeat(trace, msg);
                CanaryStep::Continue
            }
            "2" if *resends < RESENDS_MAX => {
                *resends += 1;
                self.send_gap_fill(trace, msg);
                CanaryStep::Continue
            }
            "5" => {
                let _ = self.send_framed(trace, "5", &[]);
                self.close_link(trace, "Closing after Logout on canary");
                CanaryStep::Done(self.recover_canary_disconnect(lab, trace).map(Box::new))
            }
            _ => CanaryStep::Continue,
        }
    }

    fn recover_canary_disconnect(&mut self, lab: &Lab, trace: &mut CaseTrace) -> Option<Problem> {
        self.health.reconnects += 1;
        let ok = self
            .connect_and_logon(lab, trace)
            .map_err(|e| {
                if lab.stopped() {
                    ProbeErr::Stopped
                } else {
                    ProbeErr::Dead(e)
                }
            })
            .and_then(|()| self.probe_with_recovery(lab, trace, false));
        match ok {
            Ok(()) => {
                self.health.canary_status =
                    "Alive (reconnected & Heartbeat OK after canary disconnect)".into();
                None
            }
            Err(ProbeErr::Stopped) => {
                self.health.canary_status = "Skipped (Stopped)".into();
                None
            }
            Err(ProbeErr::Dead(err)) => Some(self.fail_canary(
                &trace.ids,
                &format!("OMS disconnected on canary and failed recovery: {err}"),
            )),
        }
    }

    fn fail_canary(&mut self, ids: &[u64], reason: &str) -> Problem {
        self.health.oms_survived = false;
        self.health.canary_status = format!("Failed: {reason}");
        Problem {
            severity: Severity::MustFix,
            fix_first: true,
            area: Area::Scenario,
            direction: Direction::Received,
            rule: "fuzz.canary".into(),
            tag: None,
            kind: "D".into(),
            message: "Negative & fuzz".into(),
            public: false,
            title: "Fuzz Canary · Final valid order check failed".into(),
            what: reason.to_owned(),
            why: "After the negative/fuzz run completed, the OMS failed to stay responsive to a clean valid NewOrderSingle (35=D).".into(),
            fix: "Inspect OMS logs and the last negative cases prior to the canary check.".into(),
            expected: "OMS replies cleanly with 35=8 (or stays responsive to Heartbeat).".into(),
            hits: ids
                .iter()
                .map(|&id| Hit {
                    id,
                    observed: self.health.canary_status.clone(),
                })
                .collect(),
        }
    }

    fn graceful_shutdown(&mut self, lab: &Lab) {
        if self.link.is_none() {
            return;
        }
        let mut trace = CaseTrace::new(self.capture.ms());
        let _ = self.send_framed(&mut trace, "5", &[(58, "Fuzz suite complete".into())]);
        let start = Instant::now();
        let wait = Duration::from_millis(self.options.reply_ms.min(REACTION_CAP_MS));
        while start.elapsed() < wait && self.link.is_some() && !lab.stopped() {
            let inputs = self.link.as_mut().map_or_else(Vec::new, Link::read);
            for item in inputs {
                match item {
                    Input::Closed => {
                        self.link = None;
                        let _ = self.capture.close();
                        return;
                    }
                    Input::Frame(bytes) => {
                        if let Some(msg) = self.record_received(&mut trace, bytes)
                            && msg.kind == "5"
                        {
                            self.close_link(&mut trace, "Clean Logout complete");
                            return;
                        }
                    }
                    Input::Garbled(_) => {
                        self.close_link(&mut trace, "Closing after shutdown");
                        return;
                    }
                }
            }
        }
        self.close_link(&mut trace, "FIXTester closed connection");
    }
}

fn pass_verdict(reaction: &str, reason: String) -> Verdict {
    Verdict {
        outcome: Outcome::Pass,
        reaction: reaction.to_owned(),
        reason,
        probe_passed: None,
        just_probed: false,
    }
}

fn describe_reject(msg: &Msg, reason_tag: u32) -> String {
    let mut parts = Vec::new();
    if let Some(code) = msg.get(reason_tag) {
        parts.push(format!("{reason_tag}={code}"));
    }
    if let Some(tag) = msg.get(371) {
        parts.push(format!("371={tag}"));
    }
    if let Some(text) = msg.get(58).filter(|t| !t.is_empty()) {
        parts.push(text.to_owned());
    }
    if parts.is_empty() {
        format!("35={}", msg.kind)
    } else {
        parts.join(", ")
    }
}

fn classify_exec_report(msg: &Msg, reaction: &mut Reaction) -> bool {
    let exec_type = msg.get(150);
    let ord_status = msg.get(39);
    if exec_type == Some("8") || ord_status == Some("8") {
        let text = msg
            .get(58)
            .filter(|t| !t.is_empty())
            .map_or_else(|| "150=8".to_owned(), |t| format!("150=8, {t}"));
        reaction.order_reject = Some(text);
        return true;
    }
    if matches!(exec_type, Some("0" | "1" | "2" | "F")) {
        let code = exec_type.unwrap_or("0");
        reaction.accepted = Some(format!("35=8 150={code}"));
        return true;
    }
    // PendingNew (150=A) or similar intermediate state: keep observing within the short window.
    false
}

fn canary_order_fields(options: &Options, utc_ms: u64) -> Vec<(u32, String)> {
    let mut fields = vec![(11, format!("FUZZ-CANARY-{utc_ms}"))];
    if !options.account.is_empty() {
        fields.push((1, options.account.clone()));
    }
    if options.version == Version::Fix42 {
        fields.push((21, "1".into()));
    }
    fields.extend([
        (55, options.symbol.clone()),
        (54, "1".into()),
        (60, stamp(utc_ms)),
        (38, "10".into()),
        (40, "2".into()),
        (44, "100.00".into()),
        (59, "0".into()),
    ]);
    fields
}

fn pace_sleep(lab: &Lab, pace_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(pace_ms);
    while Instant::now() < deadline && !lab.stopped() {
        let remain = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remain.min(Duration::from_millis(10)));
    }
}

fn problem_for_case(result: &CaseResult, ids: &[u64]) -> Option<Problem> {
    let (severity, word, why, fix, expected) = match result.outcome {
        Outcome::Fail => (
            Severity::MustFix,
            "failed",
            "A negative or malformed FIX message caused the OMS to crash, hang, return garbled FIX, or fail liveness recovery.",
            "Reproduce this exact case in isolation using its Case # / seed and inspect OMS parser & session error handling.",
            "OMS rejects, ignores safely, or disconnects cleanly and passes the liveness probe.",
        ),
        Outcome::Warning => (
            Severity::Note,
            "accepted invalid input",
            "The OMS stayed alive, but accepted a blatantly invalid application message instead of rejecting it.",
            "Tighten pre-trade / message validation for this tag or state combination.",
            "OMS rejects with Session Reject (35=3), Business Reject (35=j), or Order/Cancel Reject (35=8/9).",
        ),
        Outcome::Pass | Outcome::Skipped => return None,
    };
    let observed = if result.reaction.is_empty() {
        result.reason.clone()
    } else {
        format!("Reaction: {}", result.reaction)
    };
    Some(Problem {
        severity,
        fix_first: severity == Severity::MustFix,
        area: Area::Scenario,
        direction: Direction::Received,
        rule: format!("fuzz.{}", result.id),
        tag: None,
        kind: result.msg_type.clone(),
        message: "Negative & fuzz".into(),
        public: false,
        title: format!("Fuzz #{} · {} · {word}", result.index, result.title),
        what: result.reason.clone(),
        why: why.into(),
        fix: fix.into(),
        expected: expected.into(),
        hits: ids
            .iter()
            .map(|&id| Hit {
                id,
                observed: observed.clone(),
            })
            .collect(),
    })
}
