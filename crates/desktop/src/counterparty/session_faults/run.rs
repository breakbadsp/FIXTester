//! One scenario as a state machine. The host supplies elapsed time, connections and messages.
use super::judge::{Facts, Reject, Verdict, judge};
use super::scenario::{Rule, Scenario};
use super::{Options, Outcome, Side};
use crate::counterparty::oms::Msg;
use crate::dialect::Dialect;
use crate::transport::sync::parse_expected_seq_text;
use fix_codec::{UtcMillis, write_utc_timestamp};
use std::fmt::Write as _;

/// ResendRequests that FIXTester answers before it stops.
const RESENDS_MAX: usize = 5;
/// Connections that can close before the peer's Logon, for example old ones in the queue.
const EMPTY_CONNECTIONS_MAX: usize = 50;
/// The longest wait for the closing Logout. It does not affect a verdict.
const LEAVE_MS: u64 = 2_000;
/// How long FIXTester waits for a reaction before it checks that the peer still answers.
const QUIET_MS: u64 = 250;
/// How many numbers a skip leaves out.
const SKIP: u64 = 5;
const HOUR_MS: u64 = 3_600_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Write `chunks` one by one. They hold the same bytes as `frames`.
    Send {
        chunks: Vec<Vec<u8>>,
        frames: Vec<Vec<u8>>,
    },
    Close,
}

/// The next MsgSeqNum on each side. It continues from one scenario to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seqs {
    pub out: u64,
    pub peer: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The host must open a connection.
    Connect,
    /// Waiting for the peer's Logon.
    Logon,
    /// Waiting for the Heartbeat that proves a clean session.
    Prove,
    /// The fault was sent.
    React,
    /// Waiting for the end of a clean connection.
    Leave,
    Done,
}

/// A FIX message with each part open to damage.
struct Frame<'a> {
    begin: &'a str,
    kind: &'a str,
    sender: &'a str,
    target: &'a str,
    seq: u64,
    utc_ms: u64,
    fields: Vec<(u32, String)>,
}

impl Frame<'_> {
    /// Every field between BodyLength and CheckSum.
    fn body(&self) -> Vec<u8> {
        let mut body = format!(
            "35={}\x0149={}\x0156={}\x0134={}\x0152={}\x01",
            self.kind,
            self.sender,
            self.target,
            self.seq,
            stamp(self.utc_ms)
        );
        for (tag, value) in &self.fields {
            let _ = write!(body, "{tag}={value}\x01");
        }
        body.into_bytes()
    }

    fn bytes(&self) -> Vec<u8> {
        let body = self.body();
        envelope(self.begin, &body, body.len())
    }
}

/// Adds the framing fields. `length` is the BodyLength to declare.
fn envelope(begin: &str, body: &[u8], length: usize) -> Vec<u8> {
    let mut bytes = format!("8={begin}\x019={length}\x01").into_bytes();
    bytes.extend_from_slice(body);
    let sum = bytes.iter().copied().fold(0_u8, u8::wrapping_add);
    bytes.extend_from_slice(format!("10={sum:03}\x01").as_bytes());
    bytes
}

fn stamp(utc_ms: u64) -> String {
    let mut buffer = [0; 21];
    String::from_utf8_lossy(write_utc_timestamp(UtcMillis(utc_ms), &mut buffer)).into_owned()
}

#[allow(clippy::struct_excessive_bools)] // Independent observations.
#[derive(Debug)]
pub struct Run<'a> {
    options: &'a Options,
    scenario: Scenario,
    seqs: Seqs,
    step: Step,
    /// The fault connection, not the clean one before it.
    faulty: bool,
    since: u64,
    out: Vec<Act>,
    now: u64,
    probes: u32,
    /// The TestReqID of the open check, and when it was sent.
    probe: Option<(String, u64)>,
    probed_twice: bool,
    fault_seq: u64,
    fault_id: String,
    /// The number that a ResendRequest must start at.
    missing: u64,
    resends: usize,
    empty: usize,
    heard: bool,
    synced: bool,
    interval_ms: u64,
    /// The first and last MsgSeqNum of the peer on this connection.
    peer_first: u64,
    /// Our next MsgSeqNum if the peer refuses a reset.
    before_reset: u64,
    /// The peer's next MsgSeqNum before the disconnect.
    resume_at: u64,
    /// The replay still to come: next expected number, and the last requested.
    replay: Option<(u64, u64)>,
    ended_at: Option<u64>,
    facts: Facts,
    notes: Vec<String>,
    verdict: Option<Verdict>,
}

/// Reads the fields of a complete frame. A peer that repeats the fault, for example an empty
/// value, still shows what it did, so this takes more than the codec does.
pub(super) fn parse(dialect: Dialect, bytes: &[u8]) -> Option<Msg> {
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

fn text(value: impl ToString + Copy) -> String {
    value.to_string()
}

impl<'a> Run<'a> {
    pub fn new(options: &'a Options, scenario: Scenario, seqs: Seqs) -> Self {
        Self {
            options,
            scenario,
            seqs,
            step: Step::Connect,
            faulty: !scenario.at_logon(),
            since: 0,
            out: Vec::new(),
            now: 0,
            probes: 0,
            probe: None,
            probed_twice: false,
            fault_seq: 0,
            fault_id: String::new(),
            missing: 0,
            resends: 0,
            empty: 0,
            heard: false,
            synced: false,
            interval_ms: options.heartbeat * 1000,
            peer_first: 0,
            before_reset: 0,
            resume_at: 0,
            replay: None,
            ended_at: None,
            facts: Facts::default(),
            notes: Vec::new(),
            verdict: None,
        }
    }

    /// The frames of the fault with example numbers, for a preview.
    pub fn sample(options: &Options, scenario: Scenario) -> Vec<Vec<u8>> {
        let mut run = Run::new(options, scenario, Seqs { out: 3, peer: 3 });
        run.peer_first = 1;
        run.faulty = true;
        if scenario.at_logon() {
            run.logon_fault(false);
        } else {
            run.fault();
        }
        run.out
            .into_iter()
            .flat_map(|act| match act {
                Act::Send { frames, .. } => frames,
                Act::Close => vec![],
            })
            .collect()
    }

    pub fn wants_connection(&self) -> bool {
        self.step == Step::Connect
    }
    pub fn done(&self) -> bool {
        self.step == Step::Done
    }
    #[cfg(test)]
    pub fn decided(&self) -> bool {
        self.verdict.is_some()
    }
    /// The numbers for the next scenario.
    pub fn seqs(&self) -> Seqs {
        self.seqs
    }
    pub fn verdict(self) -> Verdict {
        self.verdict.unwrap_or_else(|| Verdict {
            outcome: Outcome::Inconclusive,
            reason: "The scenario did not finish.".into(),
            reaction: String::new(),
            notes: self.notes,
        })
    }

    // Host events.

    pub fn connected(&mut self, now: u64) {
        self.now = now;
        self.since = now;
        self.heard = false;
        self.probe = None;
        self.resends = 0;
        self.step = Step::Logon;
        if self.options.side == Side::Client {
            if self.faulty && self.scenario.at_logon() {
                self.logon_fault(false);
            } else {
                self.logon(false);
            }
        }
    }

    pub fn no_connection(&mut self, reason: &str) {
        self.unproven(reason);
    }

    /// The peer sent bytes that are not a complete FIX message.
    pub fn garbled(&mut self) {
        self.unproven("The peer sent bytes that are not a valid FIX message.");
        self.close();
    }

    pub fn closed(&mut self, now: u64) {
        self.now = now;
        match self.step {
            Step::Connect | Step::Done => {}
            Step::Leave => self.left(),
            Step::Logon if !self.heard && self.options.side == Side::Venue => {
                self.empty += 1;
                if self.empty > EMPTY_CONNECTIONS_MAX {
                    self.unproven("The peer closes each connection before its Logon.");
                } else {
                    self.step = Step::Connect;
                }
            }
            Step::Logon | Step::Prove if !self.resuming() => {
                self.unproven("The peer closed the connection before the session was clean.");
            }
            Step::Logon | Step::Prove | Step::React => {
                self.facts.closed = true;
                self.finish();
            }
        }
    }

    pub fn received(&mut self, now: u64, msg: &Msg) {
        self.now = now;
        self.heard = true;
        let seq = msg.get(34).and_then(|v| v.parse::<u64>().ok());
        let resent = msg.get(43) == Some("Y") || (msg.kind == "4" && self.replay.is_some());
        if let Some(seq) = seq
            && !resent
        {
            // A SequenceReset sets the next number itself.
            let next = (msg.kind == "4")
                .then(|| msg.get(36)?.parse().ok())
                .flatten();
            self.seqs.peer = next.unwrap_or(seq + 1);
        }
        match self.step {
            Step::Connect | Step::Done => {}
            Step::Leave => {
                if msg.kind == "5" {
                    self.left();
                }
            }
            Step::Logon => self.on_logon(msg, seq),
            Step::Prove => self.on_clean(msg),
            Step::React => self.on_reaction(msg, seq, resent),
        }
    }

    /// Runs the timers and returns what the host must do, in order.
    pub fn poll(&mut self, now: u64) -> Vec<Act> {
        self.now = now;
        let waited = now.saturating_sub(self.since);
        let reply = self.options.reply_ms;
        match self.step {
            Step::Logon | Step::Prove if waited > reply => {
                if self.resuming() && self.heard {
                    self.facts.late = true;
                    self.finish();
                } else {
                    self.unproven("The peer did not complete a clean session by the deadline.");
                }
                self.close();
            }
            Step::Leave if waited > reply.min(LEAVE_MS) => self.left(),
            Step::React => self.tick(),
            _ => {}
        }
        std::mem::take(&mut self.out)
    }

    // Clean session.

    fn resuming(&self) -> bool {
        self.faulty && self.scenario == Scenario::Disconnect && self.resume_at > 0
    }

    fn on_logon(&mut self, msg: &Msg, seq: Option<u64>) {
        if msg.kind == "5" {
            self.refused(msg);
            return;
        }
        if msg.kind != "A" {
            self.unproven(&format!(
                "The peer's first message is 35={}, not a Logon.",
                msg.kind
            ));
            self.close();
            return;
        }
        let seq = seq.unwrap_or(0);
        let reset = msg.get(141) == Some("Y");
        self.peer_first = seq;
        if self.resuming() && !reset && seq < self.resume_at {
            self.facts.violation = Some(format!(
                "The new Logon has MsgSeqNum {seq}. The peer already used it: the next is {}.",
                self.resume_at
            ));
            self.finish();
            self.close();
            return;
        }
        if self.options.side == Side::Venue {
            self.interval_ms = msg
                .get(108)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_mul(1000);
            if reset {
                self.seqs.out = 1;
            }
            if self.faulty && self.scenario.at_logon() {
                self.logon_fault(reset);
                return;
            }
            self.logon(reset);
        }
        self.step = Step::Prove;
        self.probe();
    }

    /// The peer ended a session that had no fault yet.
    fn refused(&mut self, msg: &Msg) {
        let words = msg.get(58).unwrap_or_default().to_owned();
        if self.resuming() {
            self.facts.logout = Some(words);
            self.finish();
            self.close();
            return;
        }
        let expected = parse_expected_seq_text(&words).filter(|n| *n != self.seqs.out);
        if let Some(expected) = expected
            && !self.synced
        {
            self.synced = true;
            self.notes.push(format!(
                "The peer expected MsgSeqNum {expected}. FIXTester continued from there."
            ));
            self.seqs.out = expected;
            self.close();
            self.step = Step::Connect;
            return;
        }
        let words = if words.is_empty() {
            String::new()
        } else {
            format!(": \"{words}\"")
        };
        self.unproven(&format!(
            "The peer refused a clean session with a Logout{words}."
        ));
        self.close();
    }

    fn on_clean(&mut self, msg: &Msg) {
        match msg.kind.as_str() {
            "5" => self.refused(msg),
            "3" => {
                let words = msg.get(58).unwrap_or("no text");
                self.unproven(&format!("The peer rejected a valid message: {words}."));
                self.close();
            }
            "1" => self.heartbeat(msg),
            "2" => {
                self.fill(msg);
                self.probe();
            }
            "0" if self.answers_probe(msg) => {
                if self.resuming() {
                    self.facts.alive = true;
                    self.finish();
                    self.leave();
                } else if self.faulty {
                    self.fault();
                } else {
                    self.leave();
                }
            }
            _ => {}
        }
    }

    /// Ends a clean connection with a Logout.
    fn leave(&mut self) {
        self.message("5", vec![]);
        self.step = Step::Leave;
        self.since = self.now;
    }

    fn left(&mut self) {
        self.close();
        if self.verdict.is_some() {
            self.step = Step::Done;
        } else {
            self.faulty = true;
            self.step = Step::Connect;
        }
    }

    // Fault.

    fn react(&mut self) {
        self.step = Step::React;
        self.since = self.now;
        self.probe = None;
        self.probed_twice = false;
        self.resends = 0;
        self.facts = Facts::default();
    }

    /// The faulty side of a Logon exchange.
    fn logon_fault(&mut self, reset: bool) {
        self.react();
        let real = self.seqs.out;
        self.fault_seq = real;
        self.missing = real;
        self.fault_id = self.id("FAULT");
        let mut fields = self.logon_fields(reset);
        let set = |fields: &mut Vec<(u32, String)>, tag: u32, value: Option<&str>| {
            fields.retain(|(t, _)| *t != tag);
            if let Some(value) = value {
                fields.push((tag, value.to_owned()));
            }
        };
        match self.scenario {
            Scenario::LogonNotFirst => {
                let id = self.fault_id.clone();
                self.message("1", vec![(112, id)]);
                return;
            }
            Scenario::LogonRefused => {
                self.message("5", vec![(58, "Logon refused by the test".into())]);
                return;
            }
            Scenario::LogonWrongCompId => {
                let mut frame = self.frame("A", fields);
                frame.sender = "WRONG";
                let bytes = frame.bytes();
                self.seqs.out += 1;
                self.send(bytes);
                return;
            }
            Scenario::LogonWrongCredentials => set(&mut fields, 554, Some("wrong-password")),
            Scenario::LogonMissingCredentials => {
                set(&mut fields, 553, None);
                set(&mut fields, 554, None);
            }
            Scenario::LogonBadHeartbeat => set(&mut fields, 108, Some("-1")),
            Scenario::LogonSeqTooLow | Scenario::LogonSeqTooHigh if reset => {
                self.unproven(
                    "The peer resets its numbers on each Logon (141=Y), so the reply must have 34=1.",
                );
                self.close();
                return;
            }
            Scenario::LogonSeqTooLow => self.fault_seq = real.saturating_sub(1).max(1),
            Scenario::LogonSeqTooHigh => self.fault_seq = real + SKIP,
            Scenario::LogonReset => {
                if reset {
                    self.notes
                        .push("The peer asked for the reset itself.".into());
                }
                set(&mut fields, 141, Some("Y"));
                self.fault_seq = 1;
            }
            _ => {}
        }
        let mut frame = self.frame("A", fields);
        frame.seq = self.fault_seq;
        let bytes = frame.bytes();
        // Keep the higher number: a peer can recover from a gap, not from a low number.
        self.seqs.out = self.seqs.out.max(self.fault_seq + 1);
        if self.scenario == Scenario::LogonReset {
            self.before_reset = self.seqs.out;
            self.seqs.out = 2;
        }
        self.send(bytes);
    }

    /// Sends the fault of a session that is already clean.
    #[allow(clippy::too_many_lines)] // One arm for each scenario.
    fn fault(&mut self) {
        let next = self.seqs.out;
        let peer = (self.peer_first, self.seqs.peer.saturating_sub(1));
        self.react();
        self.fault_seq = next;
        self.missing = next;
        self.fault_id = self.id("FAULT");
        let id = self.fault_id.clone();
        let request = vec![(112, id.clone())];
        match self.scenario {
            Scenario::Disconnect => {
                self.resume_at = self.seqs.peer;
                self.close();
                self.step = Step::Connect;
            }
            Scenario::Silence => {
                if self.interval_ms == 0 {
                    self.unproven("The session has no heartbeat interval (108=0).");
                    self.close();
                }
            }
            Scenario::Logout => self.message("5", vec![]),
            Scenario::SplitFrames => {
                let bytes = self.next("1", request);
                self.out.push(Act::Send {
                    chunks: bytes.chunks(3).map(<[u8]>::to_vec).collect(),
                    frames: vec![bytes],
                });
            }
            Scenario::CoalescedFrames => {
                let frames = vec![
                    self.next("1", request),
                    self.next("1", vec![(112, format!("{id}-2"))]),
                ];
                self.out.push(Act::Send {
                    chunks: vec![frames.concat()],
                    frames,
                });
            }
            Scenario::GarbageBytes => self.send(b"\0\xffnot a FIX message\r\n".to_vec()),
            Scenario::BadChecksum => {
                let mut bytes = self.next("1", request);
                // The last digit of 10=nnn.
                let digit = bytes.len() - 2;
                bytes[digit] = b'0' + (bytes[digit] - b'0' + 1) % 10;
                self.send(bytes);
            }
            Scenario::BadBodyLength => {
                let body = self.frame("1", request).body();
                self.seqs.out += 1;
                self.send(envelope(self.begin(), &body, body.len() + 1));
            }
            Scenario::SecondLogon => {
                let fields = self.logon_fields(false);
                self.message("A", fields);
            }
            Scenario::SequenceGap => {
                self.seqs.out += 1;
                self.fault_seq = self.seqs.out;
                self.message("1", request);
            }
            Scenario::SeqTooLow | Scenario::PossDupDuplicate => {
                self.fault_seq = next - 1;
                let mut fields = request;
                if self.scenario == Scenario::PossDupDuplicate {
                    let now = stamp(self.utc());
                    fields.splice(0..0, [(43, text("Y")), (122, now)]);
                }
                let mut frame = self.frame("1", fields);
                frame.seq = next - 1;
                let bytes = frame.bytes();
                self.send(bytes);
            }
            Scenario::ResendFinite | Scenario::ResendToInfinity => {
                self.replay = Some(peer);
                let end = if self.scenario == Scenario::ResendFinite {
                    peer.1
                } else {
                    0
                };
                self.message("2", vec![(7, text(peer.0)), (16, text(end))]);
            }
            Scenario::GapFill | Scenario::SequenceReset => {
                let flag = if self.scenario == Scenario::GapFill {
                    "Y"
                } else {
                    "N"
                };
                self.message("4", vec![(123, text(flag)), (36, text(next + SKIP))]);
                self.seqs.out = next + SKIP;
            }
            Scenario::ResetBackwards => {
                self.message("4", vec![(123, text("N")), (36, text(1))]);
                // Test 11c: the peer does not count this message.
                self.seqs.out = next;
            }
            Scenario::GapFillBackwards => {
                self.message("4", vec![(123, text("Y")), (36, text(next - 1))]);
            }
            Scenario::PossDupNoOrigTime => {
                self.message("1", vec![(43, text("Y")), (112, id)]);
            }
            Scenario::PossDupLateOrigTime => {
                let ahead = stamp(self.utc() + HOUR_MS);
                self.message("1", vec![(43, text("Y")), (122, ahead), (112, id)]);
            }
            Scenario::MissingRequired => self.message("1", vec![]),
            Scenario::DuplicateTag => {
                self.message("1", vec![(112, id.clone()), (112, format!("{id}-2"))]);
            }
            Scenario::EmptyValue => {
                self.fault_id.clear();
                self.message("1", vec![(112, String::new())]);
            }
            Scenario::WrongType => self.message("2", vec![(7, text("ABC")), (16, text(0))]),
            Scenario::InvalidEnum => {
                self.message("4", vec![(123, text("X")), (36, text(next + 1))]);
            }
            Scenario::WrongGroupCount => self.message(
                "B",
                vec![
                    (148, text("FIXTester session test")),
                    (33, text(2)),
                    (58, text("One line where 33 says two")),
                ],
            ),
            Scenario::UnknownTag => self.message("1", vec![(112, id), (4999, text("X"))]),
            Scenario::UnknownMsgType => self.message("ZZ", vec![(58, text("Unknown type"))]),
            Scenario::WrongCompId | Scenario::WrongBeginString | Scenario::StaleSendingTime => {
                let mut frame = self.frame("1", request);
                match self.scenario {
                    Scenario::WrongCompId => frame.sender = "WRONG",
                    Scenario::WrongBeginString => frame.begin = "FIX.4.1",
                    _ => frame.utc_ms = frame.utc_ms.saturating_sub(HOUR_MS),
                }
                let bytes = frame.bytes();
                self.seqs.out += 1;
                self.send(bytes);
            }
            // `logon_fault` sends these.
            Scenario::LogonWrongCompId
            | Scenario::LogonWrongCredentials
            | Scenario::LogonMissingCredentials
            | Scenario::LogonRefused
            | Scenario::LogonBadHeartbeat
            | Scenario::LogonNotFirst
            | Scenario::LogonSeqTooLow
            | Scenario::LogonSeqTooHigh
            | Scenario::LogonReset => {}
        }
    }

    // Reaction.

    /// A valid TestRequest after the fault shows whether the session goes on.
    fn probes_after_fault(&self) -> bool {
        // An initiator must not send before the Logon reply, so the reply starts that check.
        let logged_on = self.options.side == Side::Venue
            || !self.scenario.at_logon()
            || self.facts.processed > 0;
        logged_on
            && self.replay.is_none()
            && !matches!(
                self.scenario.spec().rule,
                Rule::Logout | Rule::Silence | Rule::Refused
            )
    }

    fn tick(&mut self) {
        let reply = self.options.reply_ms;
        let waited = self.now.saturating_sub(self.since);
        if let Some(at) = self.ended_at {
            // The peer sent a Logout. Give it time to disconnect.
            if self.now.saturating_sub(at) > reply.min(LEAVE_MS) {
                self.finish();
                self.close();
            }
            return;
        }
        if self.scenario == Scenario::Silence {
            let due = if self.facts.test_request { 3 } else { 2 };
            if waited > self.interval_ms.saturating_mul(due).saturating_add(reply) {
                self.facts.late = true;
                self.finish();
                self.close();
            }
            return;
        }
        let deadline = match &self.probe {
            Some((_, sent)) => sent + reply,
            None if self.probes_after_fault() => {
                if waited >= QUIET_MS.min(reply / 4) {
                    self.probe();
                }
                return;
            }
            None => self.since + reply,
        };
        if self.now > deadline {
            self.facts.late = true;
            self.finish();
            self.close();
        } else if self.scenario == Scenario::BadBodyLength
            && !self.probed_twice
            && self.now > deadline - reply / 2
            && self.facts.resend.is_none()
        {
            // A wrong length can take the start of the next message with it.
            self.probed_twice = true;
            let sent = self.probe.take();
            self.probe();
            if let (Some(probe), Some((_, at))) = (&mut self.probe, sent) {
                probe.1 = at;
            }
        }
    }

    fn on_reaction(&mut self, msg: &Msg, seq: Option<u64>, resent: bool) {
        if self.replay.is_some() && resent {
            self.on_replay(msg, seq);
            return;
        }
        if self.scenario == Scenario::Silence {
            match msg.kind.as_str() {
                "1" => self.facts.test_request = true,
                "5" => {
                    self.facts.logout = Some(msg.get(58).unwrap_or_default().to_owned());
                    self.ended_at = Some(self.now);
                }
                _ => {}
            }
            return;
        }
        if self.scenario == Scenario::LogonRefused && msg.kind != "5" {
            self.facts.used = Some(format!("35={}", msg.kind));
            self.finish();
            self.close();
            return;
        }
        match msg.kind.as_str() {
            "0" if self.answers_probe(msg) => {
                self.facts.alive = true;
                self.finish();
                if self.step == Step::Done {
                    self.leave();
                }
            }
            "0" => self.on_echo(msg),
            "1" => {
                self.facts.test_request = true;
                self.heartbeat(msg);
            }
            "2" => self.on_resend_request(msg),
            "3" => self.on_reject(msg),
            "j" if msg.get(45).is_none_or(|v| v == text(self.fault_seq)) => {
                self.facts.business = Some(msg.get(380).unwrap_or("(none)").to_owned());
            }
            "5" => {
                self.facts.logout = Some(msg.get(58).unwrap_or_default().to_owned());
                if self.scenario == Scenario::Logout {
                    self.finish();
                    self.close();
                } else {
                    self.message("5", vec![]);
                    self.ended_at = Some(self.now);
                }
            }
            "A" => {
                self.facts.processed += 1;
                self.peer_first = seq.unwrap_or(0);
                if self.scenario == Scenario::LogonReset {
                    self.facts.reset_ok = msg.get(141) == Some("Y") && seq == Some(1);
                }
                if self.scenario.at_logon() && self.probe.is_none() {
                    self.probe();
                }
            }
            _ => {}
        }
    }

    /// A Heartbeat that can answer the TestRequest of the scenario.
    fn on_echo(&mut self, msg: &Msg) {
        let count = self.facts.processed;
        let second = format!("{}-2", self.fault_id);
        if let Some(id) = msg.get(112)
            && (id == self.fault_id || id == second)
        {
            if self.scenario == Scenario::CoalescedFrames && (id == second) != (count == 1) {
                self.facts.violation =
                    Some("The peer answered the TestRequests out of order.".into());
            }
            self.facts.processed += 1;
        }
    }

    fn on_reject(&mut self, msg: &Msg) {
        let named = msg.get(45).and_then(|v| v.parse::<u64>().ok());
        if named == Some(self.fault_seq) {
            self.facts.reject.get_or_insert(Reject {
                reason: msg.get(373).map(str::to_owned),
                tag: msg.get(371).map(str::to_owned),
            });
            if self.probe.is_none() && self.probes_after_fault() {
                self.probe();
            }
        } else {
            self.facts.violation = Some(format!(
                "The Reject names MsgSeqNum {}. The faulty message has {}.",
                msg.get(45).unwrap_or("(none)"),
                self.fault_seq
            ));
        }
    }

    fn on_resend_request(&mut self, msg: &Msg) {
        let begin = msg.get(7).unwrap_or("(none)").to_owned();
        let end = msg.get(16).and_then(|v| v.parse::<u64>().ok());
        if self.facts.resend.is_none() {
            self.facts.resend_ok = begin == text(self.missing)
                && end.is_some_and(|end| end == 0 || end >= self.missing);
            self.facts.resend = Some(begin);
        }
        self.resends += 1;
        if self.resends > RESENDS_MAX {
            self.facts.violation =
                Some("The peer keeps asking for messages that FIXTester already filled.".into());
            self.finish();
            self.close();
            return;
        }
        self.fill(msg);
        if self.probes_after_fault() {
            // The fill covers an open check, so its answer can be missing.
            self.probe();
        }
    }

    fn on_replay(&mut self, msg: &Msg, seq: Option<u64>) {
        let Some((next, last)) = self.replay else {
            return;
        };
        let seq = seq.unwrap_or(0);
        let mut broken = None;
        let mut after = seq + 1;
        if seq != next {
            broken = Some(format!(
                "The replay has MsgSeqNum {seq} where {next} is due."
            ));
        } else if msg.get(43) != Some("Y") {
            broken = Some(format!(
                "The replayed message {seq} has no PossDupFlag (43=Y)."
            ));
        } else if msg.get(122).is_none() {
            broken = Some(format!(
                "The replayed message {seq} has no OrigSendingTime (122)."
            ));
        } else if msg.kind == "4" {
            after = msg.get(36).and_then(|v| v.parse().ok()).unwrap_or(0);
            if msg.get(123) != Some("Y") {
                broken = Some("The peer answered with SequenceReset Reset, not GapFill.".into());
            } else if after <= seq || after > self.seqs.peer {
                broken = Some(format!(
                    "The GapFill at {seq} has NewSeqNo {after}. The peer's next number is {}.",
                    self.seqs.peer
                ));
            } else if after > last + 1 && self.scenario == Scenario::ResendFinite {
                self.notes.push(format!(
                    "The GapFill goes to {after}, past the requested range."
                ));
            }
        } else if matches!(msg.kind.as_str(), "0" | "1" | "2" | "5" | "A") {
            broken = Some(format!(
                "The peer resent the session message 35={}. FIX requires a GapFill.",
                msg.kind
            ));
        }
        if let Some(broken) = broken {
            self.facts.violation = Some(broken);
            self.finish();
            self.close();
        } else if after > last {
            self.facts.replayed = true;
            self.replay = None;
            self.probe();
        } else {
            self.replay = Some((after, last));
        }
    }

    /// Fixes the verdict. The caller decides how the connection ends.
    fn finish(&mut self) {
        if self.scenario == Scenario::LogonReset && !self.facts.alive {
            self.seqs.out = self.seqs.out.max(self.before_reset);
        }
        let (outcome, reason) = judge(
            self.scenario,
            self.options.side,
            self.options.version,
            &self.facts,
            &mut self.notes,
        );
        self.set(outcome, reason, self.facts.describe());
    }

    fn unproven(&mut self, reason: &str) {
        self.set(Outcome::Inconclusive, reason.into(), String::new());
    }

    fn set(&mut self, outcome: Outcome, reason: String, reaction: String) {
        self.verdict.get_or_insert(Verdict {
            outcome,
            reason,
            reaction,
            notes: std::mem::take(&mut self.notes),
        });
        self.step = Step::Done;
    }

    // Messages.

    fn close(&mut self) {
        self.out.push(Act::Close);
    }

    fn utc(&self) -> u64 {
        self.options.utc_ms + self.now
    }

    fn begin(&self) -> &'static str {
        self.options.version.begin_string()
    }

    /// A TestReqID that no earlier message used.
    fn id(&mut self, prefix: &str) -> String {
        self.probes += 1;
        format!("{prefix}-{}-{}", self.utc(), self.probes)
    }

    fn frame(&self, kind: &'a str, fields: Vec<(u32, String)>) -> Frame<'a> {
        Frame {
            begin: self.begin(),
            kind,
            sender: &self.options.sender,
            target: &self.options.target,
            seq: self.seqs.out,
            utc_ms: self.utc(),
            fields,
        }
    }

    fn send(&mut self, bytes: Vec<u8>) {
        self.out.push(Act::Send {
            chunks: vec![bytes.clone()],
            frames: vec![bytes],
        });
    }

    /// The bytes of a message that uses the next MsgSeqNum.
    fn next(&mut self, kind: &'a str, fields: Vec<(u32, String)>) -> Vec<u8> {
        let bytes = self.frame(kind, fields).bytes();
        self.seqs.out += 1;
        bytes
    }

    fn message(&mut self, kind: &'a str, fields: Vec<(u32, String)>) {
        let bytes = self.next(kind, fields);
        self.send(bytes);
    }

    fn logon_fields(&self, reset: bool) -> Vec<(u32, String)> {
        let mut fields = vec![(98, text(0)), (108, text(self.interval_ms / 1000))];
        if reset {
            fields.push((141, text("Y")));
        }
        if self.options.side == Side::Client
            && let Some((user, password)) = &self.options.credentials
        {
            fields.push((553, user.clone()));
            fields.push((554, password.0.clone()));
        }
        fields
    }

    fn logon(&mut self, reset: bool) {
        let fields = self.logon_fields(reset);
        self.message("A", fields);
    }

    fn probe(&mut self) {
        let id = self.id("CHECK");
        self.message("1", vec![(112, id.clone())]);
        self.probe = Some((id, self.now));
        if self.step == Step::Prove {
            self.since = self.now;
        }
    }

    fn answers_probe(&self, msg: &Msg) -> bool {
        self.probe
            .as_ref()
            .is_some_and(|(id, _)| msg.get(112) == Some(id))
    }

    fn heartbeat(&mut self, msg: &Msg) {
        let id = msg.get(112).filter(|id| !id.is_empty());
        let echo = id.map(|id| (112, id.to_owned())).into_iter().collect();
        self.message("0", echo);
    }

    /// Answers a ResendRequest: FIXTester sends only session messages, so one GapFill is enough.
    fn fill(&mut self, msg: &Msg) {
        let Some(begin) = msg.get(7).and_then(|v| v.parse::<u64>().ok()) else {
            return;
        };
        if begin == 0 || begin >= self.seqs.out {
            return;
        }
        let now = stamp(self.utc());
        let mut frame = self.frame(
            "4",
            vec![
                (43, text("Y")),
                (122, now),
                (123, text("Y")),
                (36, text(self.seqs.out)),
            ],
        );
        frame.seq = begin;
        let bytes = frame.bytes();
        self.send(bytes);
    }
}
