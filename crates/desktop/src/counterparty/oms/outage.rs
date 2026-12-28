//! Open orders across a lost connection or an OMS restart. A fixed set of orders is open when the
//! legs drop, the venue goes on filling them, and after the reconnect no execution may be lost
//! or repeated. The caller owns the sockets, the clock and the restart.
#[cfg(test)]
mod tests;

use super::script::{Part::Rest, Part::Tenths, Reply, Request, Step};
use super::{ADMIN, Leg, Msg, Options, Out, Run, SCALE, Scenario, Verdict, Wait, mix, mix::Mix};
use super::{leg_name, parse_qty};
use Reply::{Ack, CancelReject, Canceled, Fill, PendingCancel, Replaced};
use Request::{Cancel, New, ReplacePrice, ReplaceQty};
use fix_dict::Version;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

use Step::{Client as C, Venue as V};

/// How long the legs stay down, so that the OMS notices and handles the fills of this time.
const AWAY_MS: u64 = 500;
/// How long FIXTester can take to close its own connection.
const CLOSE_MS: u64 = 5_000;
/// The recovery is over when the OMS sends nothing for `QUIET_MS`, or after `RECOVERY_MS`. An OMS
/// need not take a new request before that.
const QUIET_MS: u64 = 500;
const RECOVERY_MS: u64 = 5_000;
/// How long a run with a sequence fault tries to close its orders.
const TIDY_MS: u64 = 2_000;
/// How often a leg can drop again after it came back. Each drop starts the deadlines again, so
/// without a limit an OMS that restarts all the time would never get a result.
const DROPS_MAX: u32 = 5;

/// The outages that a run asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outage {
    Client,
    Venue,
    Both,
    /// Every outage that FIXTester can cause itself.
    All,
    /// A person restarts the OMS.
    Restart,
    /// The command in the test profile restarts the OMS.
    RestartCommand,
}

impl Outage {
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Client,
        Self::Venue,
        Self::Both,
        Self::Restart,
        Self::RestartCommand,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Client => "Drop the client leg",
            Self::Venue => "Drop the venue leg",
            Self::Both => "Drop both legs",
            Self::All => "Drop each leg, then both",
            Self::Restart => "I restart the OMS",
            Self::RestartCommand => "The restart command of the profile restarts the OMS",
        }
    }

    pub(super) fn breaks(self) -> &'static [Break] {
        match self {
            Self::Client => &[Break::ClientLeg],
            Self::Venue => &[Break::VenueLeg],
            Self::Both => &[Break::BothClientFirst, Break::BothVenueFirst],
            Self::All => &[
                Break::ClientLeg,
                Break::VenueLeg,
                Break::BothClientFirst,
                Break::BothVenueFirst,
            ],
            Self::Restart | Self::RestartCommand => &[Break::Restart],
        }
    }
}

/// One outage, with its own result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Break {
    ClientLeg,
    VenueLeg,
    BothClientFirst,
    BothVenueFirst,
    Restart,
}

impl Break {
    pub fn title(self) -> &'static str {
        match self {
            Self::ClientLeg => "The client leg drops with open orders",
            Self::VenueLeg => "The venue leg drops with open orders",
            Self::BothClientFirst => "Both legs drop and the client returns first",
            Self::BothVenueFirst => "Both legs drop and the venue returns first",
            Self::Restart => "The OMS restarts with open orders",
        }
    }

    /// The legs that come back together, in order.
    fn returns(self) -> &'static [&'static [Leg]] {
        match self {
            Self::ClientLeg => &[&[Leg::Client]],
            Self::VenueLeg => &[&[Leg::Venue]],
            Self::BothClientFirst => &[&[Leg::Client], &[Leg::Venue]],
            Self::BothVenueFirst => &[&[Leg::Venue], &[Leg::Client]],
            Self::Restart => &[&[Leg::Client, Leg::Venue]],
        }
    }

    fn legs(self) -> impl Iterator<Item = Leg> {
        self.returns().iter().copied().flatten().copied()
    }
}

/// One order of the set. `before`, `flight` and `away` count its steps in each part. The rest
/// runs after the reconnect.
#[derive(Debug)]
pub(super) struct Script {
    title: &'static str,
    before: usize,
    /// Sent just before the connection drops, with no answer yet.
    flight: usize,
    away: usize,
    steps: &'static [Step],
}

pub(super) const SCRIPTS: [Script; 8] = [
    Script {
        title: "acknowledged",
        before: 2,
        flight: 0,
        away: 0,
        steps: &[
            C(New),
            V(Ack),
            C(ReplaceQty),
            V(Replaced),
            C(Cancel),
            V(Canceled),
        ],
    },
    Script {
        title: "partly filled",
        before: 3,
        flight: 1,
        away: 1,
        steps: &[
            C(New),
            V(Ack),
            V(Fill(Tenths(3))),
            V(Fill(Tenths(2))),
            V(Fill(Tenths(2))),
            C(Cancel),
            V(PendingCancel),
            V(Canceled),
        ],
    },
    Script {
        title: "pending cancel, canceled during the outage",
        before: 4,
        flight: 0,
        away: 2,
        steps: &[
            C(New),
            V(Ack),
            C(Cancel),
            V(PendingCancel),
            V(Fill(Tenths(3))),
            V(Canceled),
        ],
    },
    Script {
        title: "pending cancel, rejected during the outage",
        before: 5,
        flight: 0,
        away: 2,
        steps: &[
            C(New),
            V(Ack),
            V(Fill(Tenths(2))),
            C(Cancel),
            V(PendingCancel),
            V(Fill(Tenths(3))),
            V(CancelReject),
            C(ReplacePrice),
            V(Replaced),
            C(Cancel),
            V(Canceled),
        ],
    },
    Script {
        title: "filled during the outage",
        before: 2,
        flight: 0,
        away: 2,
        steps: &[C(New), V(Ack), V(Fill(Tenths(4))), V(Fill(Rest))],
    },
    Script {
        title: "acknowledged during the outage",
        before: 1,
        flight: 0,
        away: 2,
        steps: &[C(New), V(Ack), V(Fill(Tenths(3))), C(Cancel), V(Canceled)],
    },
    Script {
        title: "cancel sent just before the outage",
        before: 2,
        flight: 1,
        away: 0,
        steps: &[C(New), V(Ack), C(Cancel), V(Canceled)],
    },
    Script {
        title: "sent just before the outage",
        before: 0,
        flight: 1,
        away: 0,
        steps: &[C(New), V(Ack), C(Cancel), V(Canceled)],
    },
];

/// The number of orders that one outage has open.
pub(super) const ORDERS: usize = SCRIPTS.len();

/// The state of one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Link {
    Up,
    /// FIXTester closed it and keeps what it must send.
    Away,
    Between,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Act {
    Send(Out),
    Cut(Leg),
    Restart,
    Up(Leg),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub reconnect_ms: u64,
    /// How long the OMS can take to close both connections when it restarts.
    pub restart_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Before,
    /// Until this time, each leg must close.
    Falling(u64),
    Away(u64),
    /// Which group of legs returns, and until when.
    Returning(usize, u64),
    /// The OMS catches up until the first time, or at most until the second one.
    Recovering(u64, u64),
    After,
}

/// What the session layer does with one received message.
enum Seen {
    /// The application gets it.
    Deliver,
    Skip,
    Fault(String),
    Reset,
}

/// The messages of the OMS on one leg, in the order of MsgSeqNum.
#[derive(Debug, Default)]
struct Wire {
    next: Option<u64>,
    /// MsgSeqNum of the Logon on a new connection. A message up to there goes out again.
    logon: Option<u64>,
    /// Numbers that the OMS skipped after a reconnect.
    skipped: Vec<(u64, u64)>,
    /// The OMS sent a ResendRequest after a reconnect.
    asked: bool,
}

impl Wire {
    fn read(&mut self, leg: Leg, msg: &Msg) -> Seen {
        let Some(seq) = msg.get(34).and_then(|seq| seq.parse::<u64>().ok()) else {
            return Seen::Skip;
        };
        let leg = leg_name(leg);
        let next = *self.next.get_or_insert(seq);
        let again = msg.get(43) == Some("Y");
        if msg.kind == "A" {
            if msg.get(141) == Some("Y") {
                return Seen::Reset;
            }
            self.logon = Some(seq);
        }
        if msg.kind == "2" {
            self.asked |= self.logon.is_some();
        }
        if msg.kind == "4" && msg.get(123) != Some("Y") {
            // The reset mode ignores MsgSeqNum.
            return self.skip_to(next, msg);
        }
        if seq < next && !again {
            return Seen::Fault(format!(
                "The OMS sent MsgSeqNum {seq} on the {leg} leg, but {next} is the next one, and it asked for no reset: {}.",
                msg.summary()
            ));
        }
        if seq != next {
            // A repeat, or a message after a gap, which the OMS sends again.
            return Seen::Skip;
        }
        if msg.kind == "4" {
            return self.skip_to(next, msg);
        }
        self.next = Some(next + 1);
        if ADMIN.contains(&msg.kind.as_str()) {
            return Seen::Skip;
        }
        if self.logon.is_some_and(|logon| seq <= logon) && !(again && msg.get(122).is_some()) {
            return Seen::Fault(format!(
                "The OMS sent message {seq} on the {leg} leg again without PossDupFlag (43=Y) and OrigSendingTime (122): {}.",
                msg.summary()
            ));
        }
        Seen::Deliver
    }

    fn skip_to(&mut self, next: u64, msg: &Msg) -> Seen {
        let new = msg.get(36).and_then(|new| new.parse::<u64>().ok());
        if let Some(new) = new.filter(|new| *new > next) {
            if self.logon.is_some() {
                self.skipped.push((next, new - 1));
            }
            self.next = Some(new);
        }
        Seen::Skip
    }
}

/// One outage as a pure state machine.
pub(super) struct Case<'a> {
    kind: Break,
    scripts: &'static [Script],
    pub mix: Mix<'a>,
    limits: Limits,
    phase: Phase,
    wires: [Wire; 2],
    /// Messages that wait until their leg is up or away.
    held: [VecDeque<Out>; 2],
    /// CumQty and LeavesQty of each venue report of an order, and the last one that the client
    /// got.
    states: Vec<(Vec<(u128, u128)>, usize)>,
    /// A sequence fault, and when it occurred.
    fault: Option<(String, u64)>,
    stopped: Option<String>,
    /// When a leg dropped again after the reconnect.
    lost: Option<u64>,
    /// How often that occurred.
    drops: u32,
    notes: Vec<String>,
}

impl<'a> Case<'a> {
    /// `options` has one entry for each script, each with its own quantity. `first` makes the
    /// IDs differ between the outages of a run.
    pub fn new(
        kind: Break,
        scripts: &'static [Script],
        options: &'a [Options],
        first: usize,
        limits: Limits,
    ) -> Self {
        let runs: Vec<_> = options
            .iter()
            .zip(scripts)
            .enumerate()
            .map(|(index, (options, script))| Run {
                title: script.title,
                steps: script.steps,
                own_pending: true,
                ..Run::new(options, Scenario::NewAck, first + index)
            })
            .collect();
        let states = options.iter().map(|one| {
            let qty = u128::from(one.qty) * SCALE;
            (vec![(0, qty)], 0)
        });
        Self {
            kind,
            scripts,
            states: states.collect(),
            mix: Mix::in_turn(runs, turns(scripts, |script| script.before), String::new()),
            limits,
            phase: Phase::Before,
            wires: Default::default(),
            held: Default::default(),
            fault: None,
            stopped: None,
            lost: None,
            drops: 0,
            notes: Vec::new(),
        }
    }

    /// Why the test could not go on, if it could not.
    pub fn stopped(&self) -> Option<&str> {
        self.stopped.as_deref()
    }

    /// Each leg came back.
    pub fn resumed(&self) -> bool {
        matches!(self.phase, Phase::Recovering(..) | Phase::After)
    }

    pub fn done(&self, now: u64) -> bool {
        let tried = self
            .fault
            .as_ref()
            .is_some_and(|(_, at)| now >= at + TIDY_MS);
        self.stopped.is_some() || tried || self.mix.done(now)
    }

    fn stop(&mut self, reason: &str) {
        self.stopped.get_or_insert(format!(
            "{reason} Its test orders can still be open in the OMS."
        ));
    }

    pub fn poll(&mut self, now: u64, links: [Link; 2]) -> Vec<Act> {
        let mut acts = Vec::new();
        let up = links == [Link::Up; 2];
        match self.phase {
            _ if self.fault.is_some() => self.send(now, links, &mut acts),
            Phase::Before if !up => self.stop("A session ended before the outage."),
            Phase::Before => {
                self.send(now, links, &mut acts);
                self.fall(now, links, &mut acts);
            }
            Phase::Falling(until) => {
                self.send(now, links, &mut acts);
                if self.kind.legs().all(|leg| links[leg.index()] == Link::Away) {
                    self.phase = Phase::Away(now + AWAY_MS);
                    self.mix
                        .turns
                        .extend(turns(self.scripts, |script| script.away));
                } else if now >= until {
                    self.stop("The OMS did not close both connections in time.");
                }
            }
            Phase::Away(until) => {
                self.send(now, links, &mut acts);
                if now >= until {
                    self.bring_up(0, now, &mut acts);
                }
            }
            Phase::Returning(group, until) => {
                self.send(now, links, &mut acts);
                let groups = self.kind.returns();
                let down = groups[group]
                    .iter()
                    .find(|leg| links[leg.index()] != Link::Up);
                match down {
                    None if group + 1 < groups.len() => self.bring_up(group + 1, now, &mut acts),
                    None if up => {
                        self.phase = Phase::Recovering(now + QUIET_MS, now + RECOVERY_MS);
                    }
                    _ if now >= until => {
                        let leg = down.map_or("other", |leg| leg_name(*leg));
                        self.stop(&format!(
                            "The OMS did not log on again on the {leg} leg within {} ms.",
                            self.limits.reconnect_ms
                        ));
                    }
                    _ => {}
                }
            }
            Phase::Recovering(quiet, end) if up => {
                self.lost = None;
                self.send(now, links, &mut acts);
                if now >= quiet.min(end) {
                    self.resume(now);
                }
            }
            Phase::After if up => {
                self.lost = None;
                self.send(now, links, &mut acts);
            }
            Phase::Recovering(..) | Phase::After => self.dropped_again(now),
        }
        acts
    }

    /// The OMS can close a new connection and open the next one.
    fn dropped_again(&mut self, now: u64) {
        if self.lost.is_none() {
            self.drops += 1;
        }
        let since = *self.lost.get_or_insert(now);
        self.extend(now);
        if self.drops > DROPS_MAX {
            self.stop(&format!(
                "The OMS dropped a leg {} times after it came back.",
                self.drops
            ));
        } else if now >= since + self.limits.reconnect_ms {
            self.stop("The OMS dropped a leg again and did not come back.");
        }
    }

    /// Drops the legs when each order is in its place. An order that cannot get there ends it.
    fn fall(&mut self, now: u64, links: [Link; 2], acts: &mut Vec<Act>) {
        if self.mix.runs.iter().any(|run| run.end.is_some()) {
            self.abandon(now);
            return;
        }
        let waits = |run: &Run<'_>| run.waiting.is_some() || !run.later.is_empty();
        if !self.mix.turns.is_empty() || self.mix.runs.iter().any(waits) {
            return;
        }
        for run in &mut self.mix.runs {
            run.ahead = true;
        }
        self.mix
            .turns
            .extend(turns(self.scripts, |script| script.flight));
        self.send(now, links, acts);
        let restarts = self.kind == Break::Restart;
        if restarts {
            acts.push(Act::Restart);
        } else {
            acts.extend(self.kind.legs().map(Act::Cut));
        }
        let limit = if restarts {
            self.limits.restart_ms
        } else {
            CLOSE_MS
        };
        self.phase = Phase::Falling(now + limit);
    }

    fn bring_up(&mut self, group: usize, now: u64, acts: &mut Vec<Act>) {
        acts.extend(self.kind.returns()[group].iter().map(|leg| Act::Up(*leg)));
        self.phase = Phase::Returning(group, now + self.limits.reconnect_ms);
    }

    fn resume(&mut self, now: u64) {
        self.phase = Phase::After;
        for run in &mut self.mix.runs {
            run.ahead = false;
        }
        self.extend(now);
        // The last turn of each order ends it.
        self.mix.turns.extend(turns(self.scripts, |script| {
            script.steps.len() + 1 - script.before - script.flight - script.away
        }));
    }

    /// Starts the deadline of each order again.
    fn extend(&mut self, now: u64) {
        for run in &mut self.mix.runs {
            if let Some((wait, _)) = run.waiting.take() {
                let deadline = run.deadline(&wait, now);
                run.waiting = Some((wait, deadline));
            }
        }
    }

    /// Ends each order that is still running. The venue then cancels it.
    fn abandon(&mut self, now: u64) {
        for run in self.mix.runs.iter_mut().filter(|run| run.end.is_none()) {
            run.waiting = None;
            run.decline(
                now,
                "The test stopped before this order was finished.".into(),
            );
            run.abandoned = true;
        }
    }

    fn send(&mut self, now: u64, links: [Link; 2], acts: &mut Vec<Act>) {
        for out in self.mix.poll(now) {
            self.sent(&out);
            self.held[out.leg.index()].push_back(out);
        }
        for (held, link) in self.held.iter_mut().zip(links) {
            if link != Link::Between {
                acts.extend(held.drain(..).map(Act::Send));
            }
        }
    }

    fn sent(&mut self, out: &Out) {
        let msg = Msg {
            kind: out.kind.into(),
            fields: out.fields.clone(),
        };
        if out.leg == Leg::Venue
            && let Some(state) = state(&msg)
            && let Some(index) = self.mix.by_id(out.leg, &msg)
        {
            self.states[index].0.push(state);
        }
    }

    /// A connection opened on this leg.
    pub fn opened(&mut self, leg: Leg) {
        self.wires[leg.index()].logon = None;
    }

    /// Reads one message from the OMS. `late` tells that it is about an order of an earlier test.
    pub fn received(&mut self, leg: Leg, msg: &Msg, late: bool, now: u64) {
        if let Phase::Recovering(quiet, _) = &mut self.phase {
            *quiet = now + QUIET_MS;
        }
        match self.wires[leg.index()].read(leg, msg) {
            Seen::Skip => {}
            Seen::Reset => self.stop(&format!(
                "The OMS reset the sequence numbers on the {} leg (141=Y), so it cannot ask for the messages that it missed. FIXTester did not accept the reset.",
                leg_name(leg)
            )),
            Seen::Fault(reason) => {
                if self.fault.is_none() {
                    self.fault = Some((reason, now));
                    self.abandon(now);
                }
            }
            Seen::Deliver if late => {}
            Seen::Deliver => {
                if !self.lawful(leg, msg, now) {
                    self.mix.received(leg, msg.clone(), now);
                    self.progressed(leg, msg);
                }
            }
        }
    }

    /// Handles what an OMS may do on its own after an outage. Returns false for the rest.
    fn lawful(&mut self, leg: Leg, msg: &Msg, now: u64) -> bool {
        let Some(index) = self.mix.by_id(leg, msg) else {
            return false;
        };
        let run = &self.mix.runs[index];
        let name = self.mix.name(index);
        let again = msg.get(97) == Some("Y");
        let id = |tag| msg.get(tag).unwrap_or_default();
        let repeated = run.order.venue.used.iter().any(|used| used == id(11));
        match (leg, msg.kind.as_str()) {
            (Leg::Venue, "H") => {
                self.notes
                    .push(format!("The OMS asked the venue for the state of {name}."));
                self.reply(index, Reply::StatusReport, now);
                true
            }
            (Leg::Venue, "D" | "F" | "G") if again && repeated => {
                self.notes.push(format!(
                    "The OMS sent a request for {name} again with PossResend (97=Y)."
                ));
                true
            }
            // One with a known ClOrdID is a request sent twice, and each one needs a ClOrdID.
            (Leg::Venue, "F")
                if self.phase != Phase::Before
                    && !repeated
                    && !id(11).is_empty()
                    && !awaits_cancel(run) =>
            {
                self.canceled_by_oms(index, id(11), now);
                true
            }
            (Leg::Client, "8") if again && run.client_execs.iter().any(|seen| seen == id(17)) => {
                self.notes.push(format!(
                    "The OMS sent an execution of {name} again with PossResend (97=Y)."
                ));
                true
            }
            (Leg::Client, "8") if is_status(run.options.client, msg) => {
                let (states, known) = &self.states[index];
                let holds = state(msg).is_some_and(|state| states[*known..].contains(&state));
                if holds {
                    self.notes
                        .push(format!("The OMS reported the state of {name} itself."));
                }
                holds
            }
            _ => false,
        }
    }

    fn reply(&mut self, index: usize, reply: Reply, now: u64) {
        let run = &mut self.mix.runs[index];
        let mut order = run.order.clone();
        let out = mix::reply(run, &mut order, reply, now);
        run.order = order;
        self.held[Leg::Venue.index()].push_back(out);
    }

    /// Some systems cancel every order when they lose a client. The venue accepts it.
    fn canceled_by_oms(&mut self, index: usize, id: &str, now: u64) {
        let run = &mut self.mix.runs[index];
        let open = run.order.open();
        run.order.venue.propose(id);
        run.order.pending = Some(super::Pending::Cancel);
        if run.end.is_none() {
            run.waiting = None;
            run.later.clear();
            run.ignore_rest = true;
            run.decline(
                now,
                "The OMS canceled the order itself after the disconnect, so the test could not go on with it.".into(),
            );
        } else {
            let name = self.mix.name(index);
            self.notes
                .push(format!("The OMS sent a cancel of its own for {name}."));
        }
        let reply = if open { Canceled } else { CancelReject };
        self.reply(index, reply, now);
    }

    fn progressed(&mut self, leg: Leg, msg: &Msg) {
        if leg == Leg::Client
            && let Some(state) = state(msg)
            && let Some(index) = self.mix.by_id(leg, msg)
        {
            let (states, known) = &mut self.states[index];
            if let Some(ahead) = states[*known..].iter().position(|s| *s == state) {
                *known += ahead;
            }
        }
    }

    /// The verdict over all orders.
    pub fn verdict(&self) -> Verdict {
        let mut failures: Vec<String> = Vec::new();
        let mut declined: Vec<String> = Vec::new();
        let mut notes = self.notes.clone();
        let mut differences: Vec<super::Difference> = Vec::new();
        failures.extend(self.fault.iter().map(|(reason, _)| reason.clone()));
        for (index, (run, script)) in self.mix.runs.iter().zip(self.scripts).enumerate() {
            let verdict = self.mix.judge(index);
            let name = self.mix.name(index);
            let mut line = name[..1].to_uppercase();
            line.push_str(&name[1..]);
            for note in verdict.notes {
                notes.push(format!("{line}: {note}"));
            }
            for new in verdict.differences {
                let known = |old: &super::Difference| (old.leg, &old.key) == (new.leg, &new.key);
                if !differences.iter().any(known) {
                    differences.push(new);
                }
            }
            line = format!("{line}: {}", verdict.reason);
            let asked = run
                .step
                .checked_sub(1)
                .map(|last| script.steps[last.min(script.steps.len() - 1)]);
            // The request met a system that could not reach the venue.
            let in_flight = script.flight > 0 && run.step == script.before + script.flight;
            if verdict.pass || run.abandoned {
            } else if !verdict.declined {
                failures.push(line);
            } else if !run.refused || self.phase == Phase::Before {
                declined.push(line);
            } else if in_flight {
                notes.push(line);
            } else if asked == Some(C(Cancel)) {
                failures.push(line);
            } else {
                declined.push(line);
            }
        }
        let pass = failures.is_empty() && declined.is_empty();
        let reason = if pass {
            "No execution was lost or repeated. Each open order still took a cancel or a replace."
                .into()
        } else if failures.is_empty() {
            declined.join(" ")
        } else {
            failures.extend(self.hints());
            failures.join(" ")
        };
        Verdict {
            pass,
            declined: !pass && failures.is_empty(),
            reason,
            notes,
            differences,
        }
    }

    /// What the session messages say about a lost execution.
    fn hints(&self) -> Vec<String> {
        let mut hints = Vec::new();
        let [client, venue] = &self.wires;
        if !client.skipped.is_empty() {
            let ranges: Vec<_> = client
                .skipped
                .iter()
                .map(|(from, to)| format!("{from} to {to}"))
                .collect();
            hints.push(format!(
                "On the client leg, the OMS skipped its messages {} with a gap fill.",
                ranges.join(", ")
            ));
        }
        let missed = self.kind.legs().any(|leg| leg == Leg::Venue);
        if missed && !venue.asked && venue.logon.is_some() {
            hints.push(
                "On the venue leg, the OMS sent no ResendRequest for the messages that it missed."
                    .into(),
            );
        }
        hints
    }
}

/// The orders in rounds, one step each, so that their messages alternate.
fn turns(scripts: &[Script], count: impl Fn(&Script) -> usize) -> Vec<usize> {
    let most = scripts.iter().map(&count).max().unwrap_or_default();
    (0..most)
        .flat_map(|step| {
            let left = scripts.iter().map(&count).enumerate();
            left.filter(move |(_, count)| step < *count)
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn awaits_cancel(run: &Run<'_>) -> bool {
    matches!(run.waiting, Some((Wait::Venue(Cancel), _)))
}

fn is_status(version: Version, msg: &Msg) -> bool {
    match version {
        Version::Fix42 => msg.get(20) == Some("3"),
        Version::Fix43 | Version::Fix44 => msg.get(150) == Some("I"),
    }
}

/// CumQty and LeavesQty of a report.
fn state(msg: &Msg) -> Option<(u128, u128)> {
    let number = |tag| msg.get(tag).and_then(parse_qty);
    (msg.kind == "8").then_some(())?;
    Some((number(14)?, number(151)?))
}

/// Gives each order of the set its own quantity.
pub(super) fn orders(options: &Options) -> Vec<Options> {
    let mut orders = vec![options.clone(); ORDERS];
    mix::own_quantities(&mut orders);
    orders
}
