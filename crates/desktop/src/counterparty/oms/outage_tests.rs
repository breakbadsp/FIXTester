//! A fake OMS with two FIX sessions that lose their connection. It keeps its orders and sequence
//! numbers, as a correct OMS does, unless a fault says otherwise.
use super::mix_tests::{Fault as Mixed, Fleet, pairs, picker};
use super::outage::{Act, Break, Case, Limits, Link, SCRIPTS, Script};
use super::tests::{Fault as Single, get, options, set};
use super::*;
use std::collections::{HashMap, HashSet};

/// What the OMS does wrong, or what it does in its own lawful way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Habit {
    Correct,
    // Faults.
    /// Fills the gap in place of the executions that the client missed.
    LosesMissed,
    /// Sends the missed messages again without PossDupFlag.
    NoPossDup,
    /// Sends them with PossDupFlag and without OrigSendingTime.
    NoOrigTime,
    /// Sends the last execution that the client got once more, as a new message.
    Repeats,
    /// The same, with a new ExecID.
    RepeatsAsNew,
    SequenceGoesBack,
    /// Does not ask for the messages that it missed.
    NeverAsks,
    /// Forwards the last new order again under a new ClOrdID.
    OrderTwice,
    /// Forwards the first cancel again, under the same ClOrdID and a new MsgSeqNum.
    CancelTwice,
    /// Forwards no cancel after the outage.
    DropsCancels,
    /// Refuses each cancel after the outage.
    RefusesCancels,
    /// Adds the missed quantity twice.
    WrongCum,
    /// Lawful: sends the missed executions as new messages after its Logon.
    SendsMissedAsNew,
    /// Lawful: marks a repeated execution with PossResend.
    RepeatsWithFlag,
    /// Lawful: marks a repeated request with PossResend.
    OrderTwiceWithFlag,
    /// Lawful: tells the client the state of each order.
    ReportsStatus,
    /// Lawful: asks the venue for the state of each order.
    AsksStatus,
    /// Lawful: sends its own pending reports, and relays those of the venue too or not.
    OwnPending,
    OwnPendingOnly,
    /// Lawful, and no result: cancels its orders when a leg drops.
    CancelsOnDrop,
    /// Lawful, and no result.
    Resets,
}

const FAULTS: [Habit; 12] = [
    Habit::LosesMissed,
    Habit::NoPossDup,
    Habit::NoOrigTime,
    Habit::Repeats,
    Habit::RepeatsAsNew,
    Habit::SequenceGoesBack,
    Habit::NeverAsks,
    Habit::OrderTwice,
    Habit::CancelTwice,
    Habit::DropsCancels,
    Habit::RefusesCancels,
    Habit::WrongCum,
];
const BREAKS: [Break; 5] = [
    Break::ClientLeg,
    Break::VenueLeg,
    Break::BothClientFirst,
    Break::BothVenueFirst,
    Break::Restart,
];
const LEGS: [Leg; 2] = [Leg::Client, Leg::Venue];
const LIMITS: Limits = Limits {
    reconnect_ms: 5_000,
    restart_ms: 5_000,
};

/// One leg: what each side sent, by MsgSeqNum, and what is on its way.
#[derive(Default)]
struct Wire {
    link: Option<Link>,
    /// The next number of FIXTester, and what the OMS expects.
    next: u64,
    expected: u64,
    sent: Vec<(u64, Out)>,
    to_oms: VecDeque<(u64, Out)>,
    /// The next number of the OMS, and what FIXTester expects.
    oms_next: u64,
    oms_expected: u64,
    oms_sent: Vec<(u64, Msg)>,
    from_oms: VecDeque<Msg>,
}

impl Wire {
    fn new() -> Self {
        Self {
            link: Some(Link::Up),
            next: 10,
            expected: 10,
            oms_next: 20,
            oms_expected: 20,
            ..Self::default()
        }
    }
    fn up(&self) -> bool {
        self.link == Some(Link::Up)
    }
}

struct World {
    /// The legs that must drop, and those that must return.
    falling: Vec<Leg>,
    rising: Vec<Leg>,
    habit: Habit,
    fleet: Fleet,
    wires: [Wire; 2],
    /// The last report of each order that the client leg got, and the last new order.
    reports: Vec<(usize, Msg)>,
    order: Option<Msg>,
    back: bool,
    fired: bool,
    /// What the client or the venue got shows the fault.
    shown: bool,
    /// ClOrdIDs that opened an order at the venue, and OrderIDs that the venue closed.
    placed: usize,
    closed: HashSet<String>,
}

fn with(msg: &Msg, seq: u64, again: bool, stamped: bool) -> Msg {
    let mut msg = msg.clone();
    set(&mut msg.fields, 34, &seq.to_string());
    if again {
        set(&mut msg.fields, 43, "Y");
    }
    if stamped {
        set(&mut msg.fields, 122, "20261227-10:00:00.000");
    }
    msg
}

fn admin(kind: &str, seq: u64, fields: &[(u32, &str)]) -> Msg {
    let mut fields: Vec<_> = fields.iter().map(|(t, v)| (*t, (*v).to_owned())).collect();
    fields.push((34, seq.to_string()));
    Msg {
        kind: kind.into(),
        fields,
    }
}

impl World {
    fn new(versions: [Version; 2], habit: Habit) -> Self {
        let single = match habit {
            Habit::OwnPending => Single::LocalPending,
            Habit::OwnPendingOnly => Single::LocalPendingDropRelay,
            _ => Single::None,
        };
        Self {
            habit,
            fleet: Fleet::new(versions, single, Mixed::None),
            wires: [Wire::new(), Wire::new()],
            reports: Vec::new(),
            order: None,
            back: false,
            fired: false,
            shown: false,
            placed: 0,
            closed: HashSet::default(),
            falling: Vec::new(),
            rising: Vec::new(),
        }
    }

    fn links(&self) -> [Link; 2] {
        [0, 1].map(|leg| self.wires[leg].link.unwrap())
    }

    /// FIXTester sends. The outbox keeps what a dropped leg cannot carry.
    fn sends(&mut self, out: Out) {
        if out.leg == Leg::Venue && (out.kind == "j" || get(&out.fields, 151) == Some("0")) {
            let id = get(&out.fields, 37).unwrap();
            self.closed.insert(id.to_owned());
        }
        let wire = &mut self.wires[out.leg.index()];
        assert_ne!(wire.link, Some(Link::Between), "{out:?}");
        wire.sent.push((wire.next, out.clone()));
        if wire.up() {
            wire.to_oms.push_back((wire.next, out));
        }
        wire.next += 1;
    }

    /// The OMS reads the next message of this leg.
    fn reads(&mut self, leg: Leg) {
        let (seq, out) = self.wires[leg.index()].to_oms.pop_front().unwrap();
        self.wires[leg.index()].expected = seq + 1;
        if self.back && leg == Leg::Client && out.kind == "F" {
            self.shown |= matches!(self.habit, Habit::DropsCancels | Habit::RefusesCancels);
            if self.habit == Habit::DropsCancels {
                return;
            }
            if self.habit == Habit::RefusesCancels {
                let mut fields = out.fields;
                fields.extend([(39, "8".into()), (434, "1".into()), (102, "1".into())]);
                let kind = "9".into();
                return self.oms_sends(Leg::Client, &Msg { kind, fields });
            }
        }
        for (leg, msg) in self.fleet.handle(&out) {
            self.relays(leg, msg);
        }
    }

    fn relays(&mut self, leg: Leg, mut msg: Msg) {
        if msg.kind == "D" {
            self.order = Some(msg.clone());
        }
        if leg == Leg::Client && msg.get(11) == Some("") {
            // The OMS canceled the order itself, and the client asked for nothing.
            return;
        }
        let down = !self.wires[0].up();
        if leg == Leg::Client && msg.kind == "8" {
            if self.habit == Habit::WrongCum && down && msg.get(32).is_some_and(|qty| qty != "0") {
                let sum: u64 = [14, 32]
                    .iter()
                    .map(|t| msg.get(*t).unwrap().parse::<u64>().unwrap())
                    .sum();
                set(&mut msg.fields, 14, &sum.to_string());
                self.shown = true;
            }
            let index = self.fleet.owner[msg.get(11).unwrap()];
            self.reports.retain(|(own, _)| *own != index);
            self.reports.push((index, msg.clone()));
        }
        self.oms_sends(leg, &msg);
    }

    fn oms_sends(&mut self, leg: Leg, msg: &Msg) {
        let wire = &mut self.wires[leg.index()];
        wire.oms_sent.push((wire.oms_next, msg.clone()));
        if wire.up() {
            wire.from_oms
                .push_back(with(msg, wire.oms_next, false, false));
        }
        wire.oms_next += 1;
    }

    /// The connection is gone. What was on its way is lost.
    fn drops(&mut self, leg: Leg) {
        self.falling.retain(|own| *own != leg);
        let wire = &mut self.wires[leg.index()];
        wire.link = Some(Link::Away);
        wire.to_oms.clear();
        wire.from_oms.clear();
        if self.habit == Habit::CancelsOnDrop && !std::mem::replace(&mut self.fired, true) {
            for index in 0..self.fleet.live.len() {
                let [_, venue] = self.fleet.live[index].clone();
                let id = format!("{venue}-C");
                self.fleet.owner.insert(id.clone(), index);
                let fields = vec![(11, id), (41, venue), (55, "ACME".into()), (54, "1".into())];
                let kind = "F".into();
                self.oms_sends(Leg::Venue, &Msg { kind, fields });
            }
        }
    }

    /// Both sides log on again and ask for what they missed.
    #[allow(clippy::too_many_lines)] // One habit after another.
    fn returns(&mut self, leg: Leg) {
        self.rising.retain(|own| *own != leg);
        let habit = self.habit;
        let wire = &mut self.wires[leg.index()];
        wire.link = Some(Link::Up);
        let mut logon = wire.oms_next;
        if habit == Habit::SequenceGoesBack && leg == Leg::Client {
            logon = 3;
            self.shown = true;
        }
        let reset: &[(u32, &str)] = if habit == Habit::Resets {
            logon = 1;
            &[(141, "Y")]
        } else {
            &[]
        };
        wire.from_oms.push_back(admin("A", logon, reset));
        wire.oms_next += 1;
        // The Logon of FIXTester shows the OMS what it missed.
        let missed = wire.next > wire.expected;
        self.shown |= missed && habit == Habit::NeverAsks;
        wire.next += 1;
        if missed && habit != Habit::NeverAsks {
            wire.from_oms
                .push_back(admin("2", wire.oms_next, &[(7, "1"), (16, "0")]));
            wire.oms_next += 1;
            let expected = wire.expected;
            let lost = wire.sent.iter().filter(|(seq, _)| *seq >= expected);
            wire.to_oms.extend(lost.cloned());
        }
        wire.expected = wire.next;
        // The OMS answers the ResendRequest of FIXTester.
        let from = wire.oms_expected;
        let mut again = Vec::new();
        for seq in from..logon {
            let msg = wire.oms_sent.iter().find(|(own, _)| *own == seq);
            let lost = leg == Leg::Client && habit == Habit::LosesMissed;
            self.shown |=
                msg.is_some() && (lost || matches!(habit, Habit::NoPossDup | Habit::NoOrigTime));
            if let Some((_, msg)) = msg.filter(|_| !lost && habit != Habit::SendsMissedAsNew) {
                let (flag, time) = (habit != Habit::NoPossDup, habit != Habit::NoOrigTime);
                again.push(with(msg, seq, flag, time));
                continue;
            }
            let new = (seq + 1).to_string();
            again.push(admin("4", seq, &[(43, "Y"), (123, "Y"), (36, &new)]));
            if let Some((_, msg)) = msg.filter(|_| habit == Habit::SendsMissedAsNew) {
                let msg = msg.clone();
                again.push(with(&msg, wire.oms_next, false, false));
                wire.oms_sent.push((wire.oms_next, msg));
                wire.oms_next += 1;
            }
        }
        // The resend comes first, and what is new comes in the order of its number.
        again.sort_by_key(|msg| msg.get(34).unwrap().parse::<u64>().unwrap());
        let early = again
            .iter()
            .filter(|m| m.get(34).unwrap().parse::<u64>().unwrap() < logon);
        let late = again
            .iter()
            .filter(|m| m.get(34).unwrap().parse::<u64>().unwrap() > logon);
        let request = wire.from_oms.iter().position(|m| m.kind == "2");
        let request = request.and_then(|at| wire.from_oms.remove(at));
        wire.from_oms.extend(early.cloned());
        // FIXTester sees the Logon number again as a gap fill.
        let new = (logon + 1).to_string();
        wire.from_oms
            .push_back(admin("4", logon, &[(43, "Y"), (123, "Y"), (36, &new)]));
        wire.from_oms.extend(request);
        wire.from_oms.extend(late.cloned());
        self.back = true;
        self.own_messages(leg);
    }

    /// What the OMS sends on its own after a leg returned.
    fn own_messages(&mut self, leg: Leg) {
        let once = !self.fired;
        let habit = self.habit;
        match habit {
            Habit::Repeats | Habit::RepeatsAsNew | Habit::RepeatsWithFlag
                if leg == Leg::Client && once =>
            {
                self.fired = true;
                self.shown = true;
                let expected = self.wires[0].oms_expected;
                let got = self.wires[0].oms_sent.iter().rev();
                let fill = |msg: &Msg| msg.get(32).is_some_and(|qty| qty != "0");
                let mut got = got.filter(|(seq, msg)| *seq < expected && fill(msg));
                let mut msg = got.next().unwrap().1.clone();
                match self.habit {
                    Habit::RepeatsAsNew => set(&mut msg.fields, 17, "OMS-NEW"),
                    Habit::RepeatsWithFlag => set(&mut msg.fields, 97, "Y"),
                    _ => {}
                }
                self.oms_sends(leg, &msg);
            }
            Habit::OrderTwice | Habit::OrderTwiceWithFlag if leg == Leg::Venue && once => {
                self.fired = true;
                self.shown = true;
                let expected = self.wires[1].oms_expected;
                let got = self.wires[1].oms_sent.iter().rev();
                let mut got = got.filter(|(seq, msg)| *seq < expected && msg.kind == "D");
                let mut msg = got.next().unwrap().1.clone();
                if self.habit == Habit::OrderTwice {
                    let index = self.fleet.owner[msg.get(11).unwrap()];
                    self.fleet.owner.insert("OMS-TWICE".into(), index);
                    set(&mut msg.fields, 11, "OMS-TWICE");
                } else {
                    set(&mut msg.fields, 97, "Y");
                }
                self.oms_sends(leg, &msg);
            }
            Habit::CancelTwice if leg == Leg::Venue && once => {
                self.fired = true;
                self.shown = true;
                let mut got = self.wires[1].oms_sent.iter();
                let msg = got.find(|(_, msg)| msg.kind == "F").unwrap().1.clone();
                self.oms_sends(leg, &msg);
            }
            Habit::ReportsStatus if leg == Leg::Client => {
                for (index, mut msg) in self.reports.clone() {
                    let (tag, value) = if self.fleet.versions[0] == Version::Fix42 {
                        (20, "3")
                    } else {
                        (150, "I")
                    };
                    set(&mut msg.fields, tag, value);
                    set(&mut msg.fields, 17, &format!("OMS-S{index}"));
                    self.oms_sends(leg, &msg);
                }
            }
            Habit::AsksStatus if leg == Leg::Venue => {
                for index in 0..self.fleet.live.len() {
                    let id = self.fleet.live[index][1].clone();
                    let fields = vec![(11, id), (55, "ACME".into()), (54, "1".into())];
                    let kind = "H".into();
                    self.oms_sends(leg, &Msg { kind, fields });
                }
            }
            _ => {}
        }
    }

    /// Does what FIXTester asks for. A leg drops or returns later, as one of the moves.
    fn does(&mut self, act: Act) {
        match act {
            Act::Send(out) => self.sends(out),
            Act::Cut(leg) => self.falling.push(leg),
            Act::Restart => self.falling.extend(LEGS),
            Act::Up(leg) => {
                self.wires[leg.index()].link = Some(Link::Between);
                self.rising.push(leg);
            }
        }
    }

    /// What can happen next.
    fn moves(&self) -> Vec<Move> {
        let mut moves = Vec::new();
        for leg in LEGS {
            let wire = &self.wires[leg.index()];
            moves.extend((!wire.to_oms.is_empty()).then_some(Move::Read(leg)));
            moves.extend((!wire.from_oms.is_empty()).then_some(Move::Deliver(leg)));
        }
        moves.extend(self.falling.iter().map(|leg| Move::Drop(*leg)));
        moves.extend(self.rising.iter().map(|leg| Move::Return(*leg)));
        moves
    }

    /// FIXTester reads the next message of this leg.
    fn delivers(&mut self, leg: Leg) -> Msg {
        let wire = &mut self.wires[leg.index()];
        let msg = wire.from_oms.pop_front().unwrap();
        let seq: u64 = msg.get(34).unwrap().parse().unwrap();
        if seq == wire.oms_expected {
            let new = msg.get(36).filter(|_| msg.kind == "4");
            wire.oms_expected = new.map_or(seq + 1, |new| new.parse().unwrap());
            self.placed += usize::from(msg.kind == "D" && msg.get(97).is_none());
        }
        msg
    }
}

#[derive(Debug, Clone, Copy)]
enum Move {
    Read(Leg),
    Deliver(Leg),
    Drop(Leg),
    Return(Leg),
    /// Nothing happens for a time, although something is on its way.
    Wait,
}

struct Played {
    verdict: Verdict,
    stopped: Option<String>,
    open: usize,
    shown: bool,
}

fn play(
    kind: Break,
    scripts: &'static [Script],
    versions: (Version, Version),
    habit: Habit,
    waits: usize,
    mut pick: impl FnMut(usize) -> usize,
) -> Played {
    let mut orders = vec![options(versions.0, versions.1); scripts.len()];
    super::mix::own_quantities(&mut orders);
    let mut case = Case::new(kind, scripts, &orders, 0, LIMITS);
    let mut world = World::new([versions.0, versions.1], habit);
    let (mut now, mut waits) = (0, waits);
    for leg in LEGS {
        case.received(leg, &admin("0", 19, &[]), false, now);
    }
    while !case.done(now) {
        for act in case.poll(now, world.links()) {
            if let Act::Send(out) = &act {
                // The live run stops when a message cannot be sent.
                let version = [versions.0, versions.1][out.leg.index()];
                crate::model::Application::new(version, out.kind, out.fields.clone()).unwrap();
                let mut msg = Msg {
                    kind: out.kind.into(),
                    fields: out.fields.clone(),
                };
                set(&mut msg.fields, 34, "1");
                case.mix.sender(out.leg, &msg);
            }
            world.does(act);
        }
        if case.done(now) {
            break;
        }
        let mut moves = world.moves();
        if moves.is_empty() {
            now += 100;
            assert!(now < 1_000_000, "{kind:?} {habit:?} did not finish");
            continue;
        }
        if waits > 0 && !case.resumed() && world.falling.is_empty() {
            moves.push(Move::Wait);
        }
        let at = if moves.len() == 1 {
            0
        } else {
            pick(moves.len())
        };
        match moves[at] {
            Move::Read(leg) => world.reads(leg),
            Move::Deliver(leg) => {
                let msg = world.delivers(leg);
                if msg.kind == "A" {
                    case.opened(leg);
                }
                case.received(leg, &msg, false, now);
            }
            Move::Drop(leg) => world.drops(leg),
            Move::Return(leg) => world.returns(leg),
            Move::Wait => {
                waits -= 1;
                now += 300;
            }
        }
    }
    Played {
        verdict: case.verdict(),
        stopped: case.stopped().map(str::to_owned),
        open: world.placed - world.closed.len(),
        shown: world.shown,
    }
}

/// The habit shows only when this leg drops.
fn needs(habit: Habit) -> Option<Leg> {
    match habit {
        Habit::LosesMissed
        | Habit::WrongCum
        | Habit::Repeats
        | Habit::RepeatsAsNew
        | Habit::RepeatsWithFlag
        | Habit::ReportsStatus
        | Habit::NoPossDup
        | Habit::NoOrigTime
        | Habit::SendsMissedAsNew
        | Habit::SequenceGoesBack => Some(Leg::Client),
        Habit::NeverAsks
        | Habit::OrderTwice
        | Habit::CancelTwice
        | Habit::OrderTwiceWithFlag
        | Habit::AsksStatus => Some(Leg::Venue),
        _ => None,
    }
}

fn drops(kind: Break, leg: Leg) -> bool {
    !matches!(
        (kind, leg),
        (Break::ClientLeg, Leg::Venue) | (Break::VenueLeg, Leg::Client)
    )
}

#[test]
fn a_correct_oms_passes_each_outage_in_every_version_pair_and_no_order_stays_open() {
    for versions in pairs() {
        for kind in BREAKS {
            for seed in 0..25 {
                let played = play(kind, &SCRIPTS, versions, Habit::Correct, 3, picker(seed));
                let context = format!("{versions:?} {kind:?} seed {seed}: {:#?}", played.verdict);
                assert_eq!(played.stopped, None, "{context}");
                assert!(played.verdict.pass, "{context}");
                assert_eq!(played.verdict.notes, Vec::<String>::new(), "{context}");
                assert_eq!(played.open, 0, "{context}");
            }
        }
    }
}

#[test]
fn an_oms_that_loses_or_repeats_something_in_an_outage_fails() {
    for versions in pairs() {
        let mut found: HashMap<_, usize> = FAULTS.map(|habit| (format!("{habit:?}"), 0)).into();
        for (kind, habit) in BREAKS.iter().flat_map(|k| FAULTS.map(|h| (*k, h))) {
            if needs(habit).is_some_and(|leg| !drops(kind, leg)) {
                continue;
            }
            for seed in 0..10 {
                let played = play(kind, &SCRIPTS, versions, habit, 3, picker(seed));
                let context = format!(
                    "{versions:?} {kind:?} {habit:?} seed {seed}: {:#?}",
                    played.verdict
                );
                assert_eq!(played.stopped, None, "{context}");
                let failed = !played.verdict.pass && !played.verdict.declined;
                *found.get_mut(&format!("{habit:?}")).unwrap() += usize::from(failed);
                assert_eq!(failed, played.shown, "{context}");
                assert!(failed || played.verdict.pass, "{context}");
                let word = match habit {
                    Habit::NoPossDup | Habit::NoOrigTime => "PossDupFlag",
                    Habit::SequenceGoesBack => "it asked for no reset",
                    Habit::NeverAsks => "sent no ResendRequest",
                    Habit::RefusesCancels => "refused the OrderCancelRequest",
                    Habit::DropsCancels => "No OrderCancelRequest",
                    Habit::WrongCum => "CumQty (14)",
                    _ => "the order for 1",
                };
                let reason = played.verdict.reason.to_lowercase();
                assert!(
                    !failed || reason.contains(&word.to_lowercase()),
                    "{context}"
                );
            }
        }
        assert!(
            found.values().all(|count| *count >= 10),
            "{versions:?} {found:?}"
        );
    }
}

#[test]
fn what_an_oms_may_do_after_an_outage_is_no_fault() {
    for versions in pairs() {
        for (kind, seed) in BREAKS.iter().flat_map(|k| (0..10).map(|s| (*k, s))) {
            for (habit, note) in [
                (Habit::SendsMissedAsNew, None),
                (Habit::RepeatsWithFlag, Some("PossResend")),
                (Habit::OrderTwiceWithFlag, Some("PossResend")),
                (Habit::ReportsStatus, Some("reported the state")),
                (Habit::AsksStatus, Some("asked the venue")),
                (Habit::OwnPending, Some("Extra pending report")),
                (Habit::OwnPendingOnly, Some("Extra pending report")),
            ] {
                let shows = needs(habit).is_none_or(|leg| drops(kind, leg));
                let played = play(kind, &SCRIPTS, versions, habit, 3, picker(seed));
                let context = format!(
                    "{versions:?} {kind:?} {habit:?} seed {seed}: {:#?}",
                    played.verdict
                );
                assert_eq!(played.stopped, None, "{context}");
                assert!(played.verdict.pass, "{context}");
                if let Some(note) = note.filter(|_| shows) {
                    let notes = &played.verdict.notes;
                    assert!(notes.iter().any(|n| n.contains(note)), "{context}");
                }
                assert_eq!(played.open, 0, "{context}");
            }
            let played = play(
                kind,
                &SCRIPTS,
                versions,
                Habit::CancelsOnDrop,
                3,
                picker(seed),
            );
            let context = format!("{versions:?} {kind:?} seed {seed}: {:#?}", played.verdict);
            assert!(played.verdict.declined, "{context}");
            assert!(
                played.verdict.reason.contains("canceled the order itself"),
                "{context}"
            );
            assert_eq!(played.open, 0, "{context}");
            let played = play(kind, &SCRIPTS, versions, Habit::Resets, 3, picker(seed));
            assert!(played.stopped.unwrap().contains("141=Y"));
        }
    }
}

/// Every order in which the messages of two orders and the disconnect can pass each other.
#[test]
fn every_interleaving_of_an_outage_gives_the_right_verdict() {
    let versions = (Version::Fix42, Version::Fix44);
    let mut cases = 0;
    for (scripts, kind, waits) in [
        (&SCRIPTS[1..2], Break::ClientLeg, 1),
        (&SCRIPTS[2..3], Break::ClientLeg, 1),
        (&SCRIPTS[6..7], Break::ClientLeg, 1),
        (&SCRIPTS[3..4], Break::VenueLeg, 1),
        (&SCRIPTS[6..8], Break::VenueLeg, 1),
        (&SCRIPTS[2..3], Break::BothClientFirst, 0),
        (&SCRIPTS[6..7], Break::BothVenueFirst, 0),
        (&SCRIPTS[2..3], Break::Restart, 0),
        (&SCRIPTS[7..8], Break::Restart, 0),
    ] {
        for habit in [Habit::Correct, Habit::DropsCancels] {
            let mut path: Vec<(usize, usize)> = Vec::new();
            loop {
                let mut depth = 0;
                let played = play(kind, scripts, versions, habit, waits, |limit| {
                    if depth == path.len() {
                        path.push((0, limit));
                    }
                    depth += 1;
                    path[depth - 1].0
                });
                path.truncate(depth);
                cases += 1;
                let context = format!("{kind:?} {habit:?} {path:?} {:#?}", played.verdict);
                assert_eq!(played.stopped, None, "{context}");
                if habit == Habit::Correct {
                    assert!(played.verdict.pass, "{context}");
                    assert_eq!(played.open, 0, "{context}");
                }
                while path.last().is_some_and(|(at, limit)| at + 1 == *limit) {
                    path.pop();
                }
                match path.last_mut() {
                    Some((at, _)) => *at += 1,
                    None => break,
                }
            }
        }
    }
    println!("{cases} interleavings");
    assert!(cases > 1_000, "{cases}");
}
