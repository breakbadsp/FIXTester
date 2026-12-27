//! A peer that follows the FIX session test cases, with switches for each wrong reaction.
//! It shares no session logic with the code under test.
use super::super::Side;
use std::fmt::Write as _;

/// What the peer does with a defect that it found itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The reaction of the FIX session test case.
    Right,
    /// Counts the message and says nothing.
    Ignore,
    /// Handles the message as valid.
    Process,
    /// Rejects without a reason, and goes on.
    RejectBare,
    /// Rejects with the right reason, and goes on.
    RejectOnly,
    /// Rejects with a reason that is never right, and goes on.
    RejectWrong,
    /// Rejects with the right reason, but names another message.
    RejectOther,
    /// Rejects with the right reason, then ends the session.
    RejectEnd,
    /// Logout, then disconnect.
    Logout,
    Close,
    /// Says nothing from now on, and stays connected.
    Hang,
    /// BusinessMessageReject: unsupported type.
    Unsupported,
    /// BusinessMessageReject: conditionally required field missing.
    Business,
}

impl Action {
    pub const ALL: [Self; 13] = [
        Self::Right,
        Self::Ignore,
        Self::Process,
        Self::RejectBare,
        Self::RejectOnly,
        Self::RejectWrong,
        Self::RejectOther,
        Self::RejectEnd,
        Self::Logout,
        Self::Close,
        Self::Hang,
        Self::Unsupported,
        Self::Business,
    ];
}

/// A wrong or alternative reaction to a valid message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    None,
    DropsSplit,
    AnswersFirstOnly,
    AnswersReversed,
    DiesOnGarbage,
    NoReconnect,
    ReusesSequence,
    ResetsOnLogon,
    NeverTestRequests,
    NeverDropsSilent,
    DropsWithoutTestRequest,
    ClosesOnLogout,
    IgnoresLogout,
    UsesRefusedSession,
    WaitsAfterRefusal,
    ResetWithoutFlag,
    RefusesReset,
    IgnoresReset,
    /// Skips the gap: no ResendRequest.
    IgnoresGap,
    AsksFromOne,
    /// Ignores each GapFill and asks again.
    AsksForever,
    /// Applies a skip but asks for the skipped numbers.
    AsksAfterSkip,
    AnswersGarbled,
    ResendIgnored,
    ResendRejected,
    ResendsAdmin,
    ResendWithReset,
    ResendStartsLate,
    ResendStopsEarly,
    ResendPastOwn,
    ResendWithoutPossDup,
    ResendWithoutOrigTime,
    /// A GapFill to its own next number, also for a finite range. FIX allows it.
    ResendToNext,
    LogsOutOnResend,
}

pub enum Sent {
    Message(Vec<u8>),
    Close,
}

pub struct Peer {
    /// The side of FIXTester. The peer takes the other one.
    tester: Side,
    begin: String,
    pub out: u64,
    pub expected: u64,
    interval_ms: u64,
    logged_on: bool,
    hung: bool,
    ending: bool,
    pub action: Action,
    pub quirk: Quirk,
    /// Sends nothing after this many events.
    pub mute_after: usize,
    pub events: usize,
    pub password: Option<String>,
    buffer: Vec<u8>,
    held: Vec<Vec<(u32, String)>>,
    gap: Option<u64>,
    last_heard: u64,
    test_request: Option<u64>,
    now: u64,
    connections: usize,
    outbox: Vec<Sent>,
}

type Fields = Vec<(u32, String)>;

fn get(fields: &Fields, tag: u32) -> Option<&str> {
    fields
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, v)| v.as_str())
}

impl Peer {
    pub fn new(tester: Side, begin: &str) -> Self {
        Self {
            tester,
            begin: begin.into(),
            out: 1,
            expected: 1,
            interval_ms: 1000,
            logged_on: false,
            hung: false,
            ending: false,
            action: Action::Right,
            quirk: Quirk::None,
            mute_after: usize::MAX,
            events: 0,
            password: None,
            buffer: vec![],
            held: vec![],
            gap: None,
            last_heard: 0,
            test_request: None,
            now: 0,
            connections: 0,
            outbox: vec![],
        }
    }

    pub fn take(&mut self) -> Vec<Sent> {
        let mut sent = std::mem::take(&mut self.outbox);
        let room = self.mute_after.saturating_sub(self.events);
        self.events += sent.len();
        sent.truncate(room);
        sent
    }

    /// Returns false when the peer does not open or take the connection.
    pub fn connect(&mut self, now: u64) -> bool {
        self.connections += 1;
        if self.quirk == Quirk::NoReconnect && self.connections > 1 {
            return false;
        }
        if self.quirk == Quirk::ReusesSequence && self.connections > 1 {
            self.out = 1;
        }
        self.now = now;
        self.last_heard = now;
        self.logged_on = false;
        self.hung = false;
        self.ending = false;
        self.gap = None;
        self.test_request = None;
        self.buffer.clear();
        self.held.clear();
        if self.tester == Side::Venue {
            self.logon();
        }
        true
    }

    pub fn disconnected(&mut self) {
        self.logged_on = false;
        self.ending = true;
    }

    fn logon(&mut self) {
        let mut fields = vec![
            (98, "0".into()),
            (108, (self.interval_ms / 1000).to_string()),
        ];
        if self.quirk == Quirk::ResetsOnLogon && self.tester == Side::Venue {
            self.out = 1;
            self.expected = 1;
            fields.push((141, "Y".into()));
        }
        self.send("A", &fields);
    }

    fn send(&mut self, kind: &str, fields: &[(u32, String)]) {
        let seq = self.out;
        self.out += 1;
        self.send_at(seq, kind, fields);
    }

    fn send_at(&mut self, seq: u64, kind: &str, fields: &[(u32, String)]) {
        if self.hung {
            return;
        }
        let mut body = format!("35={kind}|49=PEER|56=TESTER|34={seq}|52=20261227-10:00:00.000|");
        for (tag, value) in fields {
            write!(body, "{tag}={value}|").unwrap();
        }
        let text = format!("8={}|9={}|{body}", self.begin, body.len()).replace('|', "\x01");
        let sum = text.bytes().map(u32::from).sum::<u32>() % 256;
        self.outbox
            .push(Sent::Message(format!("{text}10={sum:03}\x01").into_bytes()));
    }

    fn close(&mut self) {
        if !self.hung && !self.ending {
            self.outbox.push(Sent::Close);
        }
        self.logged_on = false;
        self.ending = true;
    }

    fn logout(&mut self, text: &str) {
        self.send("5", &[(58, text.into())]);
        self.close();
    }

    fn reject(&mut self, seq: u64, reason: Option<u64>, tag: Option<u32>) {
        let mut fields = vec![(45, seq.to_string())];
        fields.extend(tag.map(|t| (371, t.to_string())));
        fields.extend(reason.map(|r| (373, r.to_string())));
        self.send("3", &fields);
    }

    /// Time passes. The peer runs its heartbeat timers.
    pub fn tick(&mut self, now: u64) {
        self.now = now;
        if !self.logged_on || self.hung {
            return;
        }
        let silent = now - self.last_heard;
        if let Some(at) = self.test_request {
            if now - at > self.interval_ms && self.quirk != Quirk::NeverDropsSilent {
                self.close();
            }
        } else if silent > self.interval_ms * 6 / 5 {
            match self.quirk {
                Quirk::NeverTestRequests => {}
                Quirk::DropsWithoutTestRequest => self.close(),
                _ => {
                    self.send("1", &[(112, "PEER".into())]);
                    self.test_request = Some(now);
                }
            }
        }
    }

    pub fn feed(&mut self, now: u64, chunks: &[Vec<u8>]) {
        self.now = now;
        if self.ending {
            return;
        }
        if self.quirk == Quirk::DropsSplit && chunks.len() > 1 {
            return;
        }
        let first = self.outbox.len();
        for chunk in chunks {
            self.buffer.extend_from_slice(chunk);
            self.parse();
        }
        if self.outbox.len() - first == 2 {
            match self.quirk {
                Quirk::AnswersReversed => self.outbox[first..].reverse(),
                Quirk::AnswersFirstOnly => self.outbox.truncate(first + 1),
                _ => {}
            }
        }
    }

    fn parse(&mut self) {
        while !self.buffer.is_empty() && !self.ending {
            let start = self
                .buffer
                .windows(5)
                .position(|w| w == b"8=FIX")
                .unwrap_or(self.buffer.len());
            if start > 0 && b"8=FIX".starts_with(&self.buffer) {
                return;
            }
            if start > 0 {
                self.buffer.drain(..start);
                if self.quirk == Quirk::DiesOnGarbage {
                    self.close();
                }
                continue;
            }
            // The frame ends at the first CheckSum field.
            let Some(end) = self
                .buffer
                .windows(4)
                .position(|w| w == b"\x0110=")
                .filter(|at| self.buffer.len() >= at + 8)
            else {
                return;
            };
            let frame: Vec<u8> = self.buffer.drain(..end + 8).collect();
            let text = String::from_utf8(frame).unwrap();
            let fields: Fields = text
                .split_terminator('\x01')
                .map(|f| {
                    let (tag, value) = f.split_once('=').unwrap();
                    (tag.parse().unwrap(), value.to_owned())
                })
                .collect();
            let body = text.find("\x0135=").unwrap() + 1..=end;
            let sum = text[..=end].bytes().map(u32::from).sum::<u32>() % 256;
            let valid = get(&fields, 9) == Some(&body.count().to_string())
                && get(&fields, 10) == Some(&format!("{sum:03}"));
            if !valid && self.quirk != Quirk::AnswersGarbled {
                match self.action {
                    Action::Close => self.close(),
                    Action::Hang => self.hung = true,
                    Action::Logout => self.logout("Garbled"),
                    Action::RejectOnly | Action::RejectBare => {
                        let seq = get(&fields, 34).unwrap().parse().unwrap();
                        self.reject(seq, Some(5), None);
                    }
                    // Counts it, so the next message shows no gap.
                    Action::Ignore => self.expected += 1,
                    _ => {}
                }
                continue;
            }
            self.message(&fields);
        }
    }

    fn message(&mut self, fields: &Fields) {
        self.last_heard = self.now;
        let kind = get(fields, 35).unwrap().to_owned();
        let seq: u64 = get(fields, 34).unwrap().parse().unwrap();
        if !self.logged_on {
            self.first(fields, &kind, seq);
            return;
        }
        let dup = get(fields, 43) == Some("Y");
        let header = get(fields, 49) != Some("TESTER")
            || get(fields, 8) != Some(self.begin.as_str())
            || (dup && get(fields, 122).is_none())
            || time_defect(fields);
        let reset = kind == "4" && get(fields, 123) != Some("Y");
        if !header && !reset {
            if seq > self.expected && self.quirk != Quirk::IgnoresGap {
                self.open_gap(fields, seq);
                return;
            }
            if seq < self.expected && !dup {
                self.defect(fields, None, "too low");
                return;
            }
            if seq < self.expected {
                if self.action != Action::Right {
                    self.defect(fields, None, "duplicate");
                }
                return;
            }
        }
        if let Some((reason, tag)) = defect_of(fields, &self.begin, self.expected) {
            self.defect(fields, reason, tag);
            return;
        }
        self.handle(fields, &kind, seq);
    }

    fn open_gap(&mut self, fields: &Fields, seq: u64) {
        let begin = match self.quirk {
            Quirk::AsksFromOne => 1,
            _ => self.expected,
        };
        if self.gap.is_none() {
            self.send("2", &[(7, begin.to_string()), (16, "0".into())]);
        }
        self.gap = Some(seq);
        self.held.push(fields.clone());
    }

    /// The first message of a connection.
    fn first(&mut self, fields: &Fields, kind: &str, seq: u64) {
        let reset = get(fields, 141) == Some("Y");
        let asked = self.quirk == Quirk::ResetsOnLogon && self.tester == Side::Venue;
        if kind == "5" {
            match self.quirk {
                Quirk::UsesRefusedSession => self.send("0", &[]),
                Quirk::WaitsAfterRefusal => {}
                _ => self.close(),
            }
            return;
        }
        let interval = get(fields, 108).and_then(|v| v.parse::<u64>().ok());
        let bad_password = self
            .password
            .as_deref()
            .is_some_and(|p| get(fields, 554) != Some(p));
        // A Logon with 141=Y has MsgSeqNum 1.
        let bad_reset = reset && seq != 1;
        if kind != "A"
            || get(fields, 49) != Some("TESTER")
            || interval.is_none()
            || bad_password
            || bad_reset
        {
            self.logon_defect(fields, kind, seq);
            return;
        }
        if reset && !asked {
            match self.quirk {
                Quirk::RefusesReset => return self.logout("No reset"),
                Quirk::IgnoresReset => {
                    self.hung = true;
                    return;
                }
                Quirk::ResetWithoutFlag => {}
                _ => {
                    self.expected = 1;
                    self.out = if self.tester == Side::Client { 1 } else { 2 };
                }
            }
        }
        if seq < self.expected && !(reset && self.quirk == Quirk::ResetWithoutFlag) {
            let text = format!(
                "MsgSeqNum too low, expecting {} but received {seq}",
                self.expected
            );
            match self.action {
                Action::Right | Action::Logout | Action::RejectEnd => self.logout(&text),
                _ => self.logon_defect(fields, kind, seq),
            }
            return;
        }
        self.accept(reset, seq);
    }

    fn accept(&mut self, reset: bool, seq: u64) {
        self.logged_on = true;
        if self.tester == Side::Client {
            let mut reply = vec![(98, "0".into()), (108, "1".into())];
            if reset && self.quirk != Quirk::ResetWithoutFlag {
                reply.push((141, "Y".into()));
            }
            self.send("A", &reply);
        }
        if seq > self.expected && self.quirk != Quirk::IgnoresGap {
            let begin = if self.quirk == Quirk::AsksFromOne {
                1
            } else {
                self.expected
            };
            self.send("2", &[(7, begin.to_string()), (16, "0".into())]);
            self.gap = Some(seq);
        } else {
            self.expected = seq + 1;
        }
    }

    fn logon_defect(&mut self, fields: &Fields, kind: &str, seq: u64) {
        match self.action {
            Action::Right | Action::Close => self.close(),
            Action::Logout => self.logout("Bad Logon"),
            Action::RejectEnd => {
                self.reject(seq, None, None);
                self.logout("Bad Logon");
            }
            Action::RejectOnly | Action::RejectBare | Action::RejectWrong => {
                self.reject(seq, None, None);
                self.logged_on = true;
                self.expected = seq + 1;
            }
            Action::Process if kind != "A" => {
                self.logged_on = true;
                self.expected = seq;
                self.handle(fields, kind, seq);
            }
            Action::Process | Action::Ignore => self.accept(false, seq.max(self.expected)),
            _ => self.hung = true,
        }
    }

    fn defect(&mut self, fields: &Fields, reason: Option<u64>, what: &str) {
        let kind = get(fields, 35).unwrap().to_owned();
        let seq: u64 = get(fields, 34).unwrap().parse().unwrap();
        let tag = what.parse().ok();
        // Test 11c does not count the message. Every other Reject does.
        let counts = seq == self.expected && what != "backwards";
        if counts {
            self.expected += 1;
        }
        let ends = matches!(what, "end" | "too low" | "version");
        let action = match self.action {
            Action::Right if matches!(what, "too low" | "version") => Action::Logout,
            Action::Right if ends => Action::RejectEnd,
            Action::Right => Action::RejectOnly,
            other => other,
        };
        match action {
            Action::Right | Action::RejectOnly => self.reject(seq, reason, tag),
            Action::RejectBare => self.reject(seq, None, tag),
            Action::RejectWrong => self.reject(seq, Some(7), tag),
            Action::RejectOther => self.reject(seq + 7, reason, tag),
            Action::RejectEnd => {
                self.reject(seq, reason, tag);
                self.logout("Fault");
            }
            Action::Logout => self.logout("Fault"),
            Action::Close => self.close(),
            Action::Hang => self.hung = true,
            Action::Ignore => {}
            Action::Process => {
                if counts {
                    self.expected -= 1;
                }
                self.handle(fields, &kind, seq);
            }
            Action::Unsupported | Action::Business => {
                let code = if action == Action::Unsupported { 3 } else { 5 };
                self.send(
                    "j",
                    &[(45, seq.to_string()), (372, kind), (380, format!("{code}"))],
                );
            }
        }
    }

    /// A message without a defect, or one that the peer wrongly takes for valid.
    fn handle(&mut self, fields: &Fields, kind: &str, seq: u64) {
        if seq == self.expected {
            self.expected += 1;
        }
        self.expected = self.expected.max(seq + 1);
        match kind {
            "1" => {
                let id = get(fields, 112).unwrap_or_default().to_owned();
                self.send("0", &[(112, id)]);
            }
            "2" => self.replay(fields),
            "4" => {
                let next: u64 = get(fields, 36).unwrap().parse().unwrap();
                if self.quirk == Quirk::AsksForever && self.gap.is_some() {
                    self.send("2", &[(7, self.expected.to_string()), (16, "0".into())]);
                    return;
                }
                if self.quirk == Quirk::AsksAfterSkip && self.gap.is_none() {
                    self.send("2", &[(7, (seq + 1).to_string()), (16, "0".into())]);
                    self.gap = Some(next);
                    return;
                }
                self.expected = next;
                self.gap = None;
                for held in std::mem::take(&mut self.held) {
                    if get(&held, 34).unwrap().parse::<u64>().unwrap() >= self.expected {
                        self.message(&held);
                    }
                }
            }
            "5" => match self.quirk {
                Quirk::ClosesOnLogout => self.close(),
                Quirk::IgnoresLogout => {}
                _ => self.logout("Bye"),
            },
            "A" => self.send("A", &[(98, "0".into()), (108, "1".into())]),
            _ => {}
        }
        if self.test_request.is_some() {
            self.test_request = None;
        }
    }

    fn replay(&mut self, fields: &Fields) {
        let begin: u64 = get(fields, 7).and_then(|v| v.parse().ok()).unwrap_or(1);
        let end: u64 = get(fields, 16).and_then(|v| v.parse().ok()).unwrap_or(0);
        let next = self.out;
        let to = if end == 0 || self.quirk == Quirk::ResendToNext {
            next
        } else {
            end + 1
        };
        let fill = |to: u64| {
            vec![
                (43, "Y".to_owned()),
                (122, "20261227-10:00:00.000".to_owned()),
                (123, "Y".to_owned()),
                (36, to.to_string()),
            ]
        };
        match self.quirk {
            Quirk::ResendIgnored => {}
            Quirk::ResendRejected => {
                let seq = get(fields, 34).unwrap().parse().unwrap();
                self.reject(seq, Some(5), None);
            }
            Quirk::LogsOutOnResend => self.logout("No resend"),
            Quirk::ResendsAdmin => {
                let mut old = fill(0);
                old.truncate(2);
                self.send_at(begin, "A", &old);
            }
            Quirk::ResendWithReset => {
                let mut reset = fill(to);
                reset[2].1 = "N".into();
                self.send_at(begin, "4", &reset);
            }
            Quirk::ResendStartsLate => self.send_at(begin + 1, "4", &fill(to)),
            Quirk::ResendStopsEarly => self.send_at(begin, "4", &fill(begin + 1)),
            Quirk::ResendPastOwn => self.send_at(begin, "4", &fill(next + 3)),
            Quirk::ResendWithoutPossDup => self.send_at(begin, "4", &fill(to)[1..]),
            Quirk::ResendWithoutOrigTime => {
                let mut bare = fill(to);
                bare.remove(1);
                self.send_at(begin, "4", &bare);
            }
            _ => {
                // An application message in the middle of the range is resent, not filled.
                self.send_at(begin, "4", &fill(begin + 1));
                let mut order = fill(0);
                order.truncate(2);
                order.push((11, "ID".into()));
                if to > begin + 1 {
                    self.send_at(begin + 1, "D", &order);
                }
                if to > begin + 2 {
                    self.send_at(begin + 2, "4", &fill(to));
                }
            }
        }
    }
}

fn minutes(stamp: &str) -> u64 {
    let part = |r: std::ops::Range<usize>| stamp[r].parse::<u64>().unwrap();
    part(6..8) * 1440 + part(9..11) * 60 + part(12..14)
}

fn time_defect(fields: &Fields) -> bool {
    let sent = minutes(get(fields, 52).unwrap());
    sent.abs_diff(super::UTC_MINUTES) > 2
        || get(fields, 122).is_some_and(|orig| minutes(orig) > sent)
}

/// The defect of a message with the right MsgSeqNum: the SessionRejectReason, and the tag or the
/// way it ends.
fn defect_of(fields: &Fields, begin: &str, expected: u64) -> Option<(Option<u64>, &'static str)> {
    let kind = get(fields, 35)?;
    let ids = fields.iter().filter(|(t, _)| *t == 112).count();
    let since_43 = begin != "FIX.4.2";
    let next = get(fields, 36).and_then(|v| v.parse::<u64>().ok());
    let seq: u64 = get(fields, 34)?.parse().ok()?;
    if get(fields, 8) != Some(begin) {
        return Some((None, "version"));
    }
    if get(fields, 49) != Some("TESTER") {
        return Some((Some(9), "end"));
    }
    if get(fields, 43) == Some("Y") && get(fields, 122).is_none() {
        return Some((Some(1), "122"));
    }
    if get(fields, 122).is_some_and(|orig| minutes(orig) > minutes(get(fields, 52).unwrap())) {
        return Some((Some(10), "122"));
    }
    if time_defect(fields) {
        return Some((Some(10), "end"));
    }
    match kind {
        "1" if ids == 0 => Some((Some(1), "112")),
        "1" if ids > 1 => Some((since_43.then_some(13), "112")),
        "1" if get(fields, 112) == Some("") => Some((Some(4), "112")),
        "1" if get(fields, 4999).is_some() => Some((Some(0), "4999")),
        "2" if get(fields, 7)?.parse::<u64>().is_err() => Some((Some(6), "7")),
        "4" if !matches!(get(fields, 123), Some("Y" | "N")) => Some((Some(5), "123")),
        "4" if get(fields, 123) == Some("Y") && next? <= seq => Some((Some(5), "36")),
        "4" if get(fields, 123) == Some("N") && next? < expected => Some((Some(5), "backwards")),
        "B" if get(fields, 33) == Some("2") => Some((since_43.then_some(16), "33")),
        "A" => Some((Some(5), "35")),
        "ZZ" => Some((Some(11), "35")),
        _ => None,
    }
}
