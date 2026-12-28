//! A fake OMS that holds several orders at the same time, and one that mixes them up.
use super::mix::{self, Fit, Mix, Rng};
use super::tests::{Fault as Single, Oms, VERSIONS, get, options, set};
use super::*;
use std::collections::{HashMap, HashSet};

/// How the OMS mixes up two orders. The first part goes to the client, the last to the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    None,
    /// The first fill of one order has the ClOrdID of another order.
    FillOnOtherOrder,
    /// The other order gets a copy of the first fill.
    FillOnBothOrders,
    /// Two orders have each other's ClOrdID on every report.
    SwappedClOrdIds,
    /// CumQty counts every order in the symbol.
    SharedCum,
    SharedOrderId,
    SharedExecId,
    /// The first cancel reject goes to another order.
    RejectOnOtherOrder,
    /// The first acknowledged request goes to another order.
    PendingOnOtherOrder,
    /// The second new order has the quantity of the first one.
    LastQuantity,
    /// The first cancel or replace names another order at the venue.
    RequestOnOtherOrder,
    /// Two orders have the same venue ClOrdID.
    SharedVenueId,
    /// Not a mix-up: each new order has a wrong price at the venue.
    WrongPrice,
    /// Not a mix-up: each new order at the venue has no ClOrdID.
    NoVenueId,
    /// Not a mix-up: each new order has a ClOrdID, a symbol and a side that no message can repeat.
    UnprintableTerms,
    /// Not a fault: the OMS itself refuses the first cancel.
    OwnRefusal,
    /// Not a fault: a business reject names the request by its MsgSeqNum only.
    RejectBySeqNum,
}

const FAULTS: [Fault; 11] = [
    Fault::FillOnOtherOrder,
    Fault::FillOnBothOrders,
    Fault::SwappedClOrdIds,
    Fault::SharedCum,
    Fault::SharedOrderId,
    Fault::SharedExecId,
    Fault::RejectOnOtherOrder,
    Fault::PendingOnOtherOrder,
    Fault::LastQuantity,
    Fault::RequestOnOtherOrder,
    Fault::SharedVenueId,
];

/// One [`Oms`] for each order, and one ID space for all of them.
pub(super) struct Fleet {
    pub(super) versions: [Version; 2],
    single: Single,
    fault: Fault,
    orders: Vec<Oms>,
    /// The order of each ClOrdID on both legs.
    pub(super) owner: HashMap<String, usize>,
    /// The current ClOrdID of each order on each leg.
    pub(super) live: Vec<[String; 2]>,
    cum: Vec<u64>,
    first_qty: Option<String>,
    fired: bool,
}

fn renamed(fields: &mut [(u32, String)], from: &str, to: &str) {
    for (_, value) in fields {
        if let Some(rest) = value.strip_prefix(from) {
            *value = format!("{to}{rest}");
        }
    }
}

impl Fleet {
    pub(super) fn new(versions: [Version; 2], single: Single, fault: Fault) -> Self {
        Self {
            versions,
            single,
            fault,
            orders: Vec::new(),
            owner: HashMap::new(),
            live: Vec::new(),
            cum: Vec::new(),
            first_qty: None,
            fired: false,
        }
    }

    pub(super) fn handle(&mut self, out: &Out) -> Vec<(Leg, Msg)> {
        let of = |tag| {
            get(&out.fields, tag)
                .and_then(|id| self.owner.get(id))
                .copied()
        };
        let index = if matches!(out.kind, "D" | "AB") {
            self.orders
                .push(Oms::new(self.versions[0], self.versions[1], self.single));
            self.live.push(Default::default());
            self.cum.push(0);
            self.orders.len() - 1
        } else {
            of(41).or_else(|| of(11)).or_else(|| of(379)).unwrap_or(0)
        };
        let own = format!("OMS-{index}-");
        let mut out = out.clone();
        renamed(&mut out.fields, &own, "OMS-");
        if self.fault == Fault::OwnRefusal
            && out.kind == "F"
            && !std::mem::replace(&mut self.fired, true)
        {
            set(&mut out.fields, 39, "0");
            set(&mut out.fields, 434, "1");
            return vec![(
                Leg::Client,
                Msg {
                    kind: "9".into(),
                    fields: out.fields,
                },
            )];
        }
        if out.leg == Leg::Client {
            let id = get(&out.fields, 11).unwrap().to_owned();
            self.owner.insert(id.clone(), index);
            self.live[index][0] = id;
        }
        let mut relayed = self.orders[index].handle(&out);
        for (leg, msg) in &mut relayed {
            renamed(&mut msg.fields, "OMS-", &own);
            if *leg == Leg::Venue && msg.kind != "H" {
                let id = msg.get(11).unwrap().to_owned();
                self.owner.insert(id.clone(), index);
                self.live[index][1] = id;
            }
        }
        relayed
            .into_iter()
            .flat_map(|(leg, msg)| self.mixed_up(index, leg, msg))
            .collect()
    }

    /// Another order that is live on both legs.
    fn other(&self, index: usize) -> Option<usize> {
        (0..self.live.len()).find(|&i| i != index && self.live[i].iter().all(|id| !id.is_empty()))
    }

    fn mixed_up(&mut self, index: usize, leg: Leg, mut msg: Msg) -> Vec<(Leg, Msg)> {
        let fill =
            leg == Leg::Client && msg.kind == "8" && get(&msg.fields, 32).is_some_and(|q| q != "0");
        if fill {
            self.cum[index] = msg.get(14).unwrap().parse().unwrap();
        }
        let other = self.other(index);
        let pending = leg == Leg::Client && matches!(msg.get(150), Some("6" | "E"));
        let new_order = matches!(msg.kind.as_str(), "D" | "AB");
        let once = match self.fault {
            Fault::FillOnOtherOrder | Fault::FillOnBothOrders => fill,
            Fault::RejectOnOtherOrder => leg == Leg::Client && msg.kind == "9",
            Fault::PendingOnOtherOrder => pending,
            Fault::RequestOnOtherOrder => matches!(msg.kind.as_str(), "F" | "G" | "AC"),
            _ => false,
        };
        if once
            && !self.fired
            && let Some(other) = other
        {
            self.fired = true;
            let copy = msg.clone();
            let tag = if leg == Leg::Venue { 41 } else { 11 };
            set(&mut msg.fields, tag, &self.live[other][leg.index()]);
            return if self.fault == Fault::FillOnBothOrders {
                vec![(leg, copy), (leg, msg)]
            } else {
                vec![(leg, msg)]
            };
        }
        match self.fault {
            Fault::SwappedClOrdIds if leg == Leg::Client && index < 2 && self.live.len() > 1 => {
                let id = self.live[1 - index][0].clone();
                set(&mut msg.fields, 11, &id);
            }
            Fault::SharedCum if fill => {
                set(
                    &mut msg.fields,
                    14,
                    &self.cum.iter().sum::<u64>().to_string(),
                );
            }
            Fault::SharedOrderId if leg == Leg::Client && msg.get(37).is_some() => {
                set(&mut msg.fields, 37, "OMS-ONE");
            }
            Fault::SharedExecId if fill => set(&mut msg.fields, 17, "OMS-LAST"),
            Fault::LastQuantity if new_order => {
                let qty = msg.get(38).unwrap().to_owned();
                let first = self.first_qty.get_or_insert(qty).clone();
                set(&mut msg.fields, 38, &first);
            }
            Fault::RejectBySeqNum if msg.kind == "j" => {
                msg.fields.retain(|(tag, _)| *tag != 379);
                let seq = self.live[index][0].clone();
                set(&mut msg.fields, 45, &seq);
            }
            Fault::WrongPrice if new_order => set(&mut msg.fields, 44, "1"),
            Fault::NoVenueId if new_order => msg.fields.retain(|(tag, _)| *tag != 11),
            Fault::UnprintableTerms if new_order => {
                for tag in [11, 54, 55] {
                    set(&mut msg.fields, tag, &format!("\u{fffd}{index}"));
                }
            }
            Fault::SharedVenueId if new_order => {
                self.owner.insert("OMS-SAME".into(), index);
                set(&mut msg.fields, 11, "OMS-SAME");
            }
            _ => {}
        }
        vec![(leg, msg)]
    }
}

/// What the fake OMS does next. Each queue keeps its order, as a TCP connection does.
#[derive(Debug, Clone, Copy)]
enum Move {
    /// The OMS reads a message from this leg.
    Read(Leg),
    /// FIXTester reads a message from this leg.
    Deliver(Leg),
}

struct Played {
    verdicts: Vec<Verdict>,
    /// Each sent message as leg, type and quantity-independent key, in the order of sending.
    sent: Vec<(Leg, String)>,
    /// New orders that reached the venue and got no last report.
    open: usize,
}

/// FIXTester's own IDs start with T and the number of the run.
fn check_sender(mix: &mut Mix, out: &Out, on_wire: &Msg) {
    let sender = mix.sender(out.leg, on_wire);
    // An ID that the OMS gave to two orders cannot tell which of them the message is for.
    if get(&out.fields, 11) == Some("OMS-SAME") {
        return;
    }
    let mut ids = out.fields.iter();
    let own = ids.find_map(|(_, value)| value.strip_prefix("T-"));
    if let Some(own) = own.and_then(|own| own.split('-').next()) {
        assert_eq!(sender.to_string(), own, "{on_wire:?}");
    }
}

/// Plays one round. `pick` chooses among the possible moves.
fn play(
    set_up: &[Options],
    scenarios: &[Scenario],
    fleet: &mut Fleet,
    seed: u32,
    mut pick: impl FnMut(usize) -> usize,
) -> Played {
    let runs: Vec<_> = scenarios
        .iter()
        .zip(set_up)
        .enumerate()
        .map(|(index, (&scenario, options))| Run::new(options, scenario, index))
        .collect();
    let mut mix = Mix::new(runs, &mut Rng::new(seed, 1), "Round 1 of 1.".into());
    let mut inbound: [VecDeque<Out>; 2] = Default::default();
    let mut outbound: [VecDeque<Msg>; 2] = Default::default();
    let mut sent = Vec::new();
    let mut placed = 0;
    let mut ended = HashSet::new();
    let mut now = 0;
    while !mix.done(now) {
        for out in mix.poll(now) {
            // The live run stops when a message cannot be sent.
            let version = fleet.versions[out.leg.index()];
            crate::model::Application::new(version, out.kind, out.fields.clone()).unwrap();
            let msg = Msg {
                kind: out.kind.into(),
                fields: out.fields.clone(),
            };
            // The ClOrdID stands for MsgSeqNum, which this test does not have.
            let mut on_wire = msg;
            let id = get(&out.fields, 11).unwrap_or_default().to_owned();
            on_wire.fields.push((34, id));
            check_sender(&mut mix, &out, &on_wire);
            sent.push((out.leg, format!("{:?}", out.fields)));
            if out.leg == Leg::Venue && (out.kind == "j" || get(&out.fields, 151) == Some("0")) {
                let order = get(&out.fields, 37).or_else(|| get(&out.fields, 379));
                ended.insert(order.unwrap().to_owned());
            }
            inbound[out.leg.index()].push_back(out);
        }
        let moves: Vec<Move> = [Leg::Client, Leg::Venue]
            .into_iter()
            .flat_map(|leg| {
                let read = (!inbound[leg.index()].is_empty()).then_some(Move::Read(leg));
                let deliver = (!outbound[leg.index()].is_empty()).then_some(Move::Deliver(leg));
                read.into_iter().chain(deliver)
            })
            .collect();
        if moves.is_empty() {
            // Nothing is on its way, so only time can go on.
            now += 100;
            assert!(now < 1_000_000, "{scenarios:?} did not finish");
            continue;
        }
        let at = if moves.len() == 1 {
            0
        } else {
            pick(moves.len())
        };
        match moves[at] {
            Move::Read(leg) => {
                let out = inbound[leg.index()].pop_front().unwrap();
                for (leg, msg) in fleet.handle(&out) {
                    outbound[leg.index()].push_back(msg);
                }
            }
            Move::Deliver(leg) => {
                let msg = outbound[leg.index()].pop_front().unwrap();
                placed += usize::from(leg == Leg::Venue && matches!(msg.kind.as_str(), "D" | "AB"));
                mix.received(leg, msg, now);
            }
        }
    }
    Played {
        verdicts: (0..scenarios.len()).map(|i| mix.verdict(i)).collect(),
        sent,
        open: placed - ended.len(),
    }
}

fn set_up(client: Version, venue: Version, count: usize) -> Vec<Options> {
    let mut all = vec![options(client, venue); count];
    mix::own_quantities(&mut all);
    all
}

fn runnable(client: Version, venue: Version) -> Vec<usize> {
    (0..Scenario::ALL.len())
        .filter(|&i| {
            let scenario = Scenario::ALL[i];
            let known = ![client, venue].contains(&Version::Fix42) || !scenario.requires_fix43();
            known && !mix::runs_alone(scenario)
        })
        .collect()
}

pub(super) fn pairs() -> impl Iterator<Item = (Version, Version)> {
    VERSIONS
        .into_iter()
        .flat_map(|client| VERSIONS.map(|venue| (client, venue)))
}

/// A choice from the generator that makes the mix, so that a failing case has only a seed.
pub(super) fn picker(seed: u32) -> impl FnMut(usize) -> usize {
    let mut rng = Rng::new(seed, 99);
    move |limit| rng.below(limit)
}

#[test]
fn a_correct_oms_passes_every_mix_in_every_version_pair_and_no_order_stays_open() {
    for (client, venue) in pairs() {
        for (seed, size) in (0..12).flat_map(|seed| [2, 4, ORDERS_MAX].map(|size| (seed, size))) {
            let all = runnable(client, venue);
            let rounds = mix::rounds(all.clone(), size, seed);
            let mut ran = rounds.concat();
            ran.sort_unstable();
            assert_eq!(ran, all, "each scenario runs once");
            assert!(rounds.iter().all(|round| round.len() <= size));
            for round in rounds {
                assert!(round.len() > 1, "{size} left an order alone");
                let scenarios: Vec<_> = round.iter().map(|&i| Scenario::ALL[i]).collect();
                let all = set_up(client, venue, scenarios.len());
                let mut fleet = Fleet::new([client, venue], Single::None, Fault::None);
                let played = play(&all, &scenarios, &mut fleet, seed, picker(seed));
                for (verdict, scenario) in played.verdicts.iter().zip(&scenarios) {
                    assert!(
                        verdict.pass,
                        "{client:?}/{venue:?} {scenario:?}: {}",
                        verdict.reason
                    );
                    assert!(
                        verdict.notes.is_empty(),
                        "{scenario:?}: {:?}",
                        verdict.notes
                    );
                    assert_eq!(verdict.reason, "Each request and reply was relayed once.");
                }
                assert_eq!(
                    played.open, 0,
                    "{client:?}/{venue:?} {scenarios:?} seed {seed}"
                );
            }
        }
    }
}

#[test]
fn an_oms_that_mixes_up_two_orders_fails_and_names_both() {
    // Each order of the mix has a fill, a cancel and a reject at some time.
    let scenarios = [
        Scenario::CancelAfterPartial,
        Scenario::CancelReject,
        Scenario::FillWhileReplacePending,
    ];
    for (client, venue) in pairs() {
        let all = set_up(client, venue, scenarios.len());
        for fault in FAULTS {
            let mut fired = 0;
            for seed in 0..40 {
                let mut fleet = Fleet::new([client, venue], Single::None, fault);
                let played = play(&all, &scenarios, &mut fleet, seed, picker(seed));
                assert_eq!(played.open, 0, "{client:?}/{venue:?} {fault:?} seed {seed}");
                let failed: Vec<_> = played.verdicts.iter().filter(|v| !v.pass).collect();
                let one_time = matches!(
                    fault,
                    Fault::FillOnOtherOrder
                        | Fault::FillOnBothOrders
                        | Fault::RejectOnOtherOrder
                        | Fault::PendingOnOtherOrder
                        | Fault::RequestOnOtherOrder
                );
                if one_time && !fleet.fired {
                    // The orders did not overlap where the fault needs it.
                    assert_eq!(failed, Vec::<&Verdict>::new());
                    continue;
                }
                if fault == Fault::SharedCum && failed.is_empty() {
                    continue;
                }
                fired += 1;
                assert!(
                    !failed.is_empty(),
                    "{client:?}/{venue:?} {fault:?} seed {seed}"
                );
                // The failure that finds the mix-up names the other order in its own sentence.
                assert!(
                    failed.iter().all(|v| !v.declined),
                    "{fault:?} seed {seed}: {failed:#?}"
                );
                let named = failed.iter().any(|v| {
                    let own = v.reason.split("At the same time").next().unwrap();
                    own.contains("the order for 1")
                });
                assert!(
                    named,
                    "{client:?}/{venue:?} {fault:?} seed {seed}: {failed:#?}"
                );
            }
            assert!(
                fired > 10,
                "{client:?}/{venue:?} {fault:?} fired {fired} times"
            );
        }
    }
}

/// What an OMS may do on its own is no mix-up, also when another order waits for the same type
/// of message.
#[test]
fn lawful_answers_of_the_oms_stay_with_their_order() {
    use Scenario::{BusinessReject, Cancel, CancelReject, PendingNewAck, ReplaceReject};
    for (client, venue) in pairs() {
        let all = set_up(client, venue, 4);
        for seed in 0..25 {
            let verdicts = |single, fault, scenarios: [Scenario; 4]| {
                let mut fleet = Fleet::new([client, venue], single, fault);
                let played = play(&all, &scenarios, &mut fleet, seed, picker(seed));
                assert_eq!(played.open, 0, "{client:?}/{venue:?} {fault:?} seed {seed}");
                played.verdicts
            };
            let mixed = [CancelReject, Cancel, CancelReject, ReplaceReject];
            let refused = verdicts(Single::None, Fault::OwnRefusal, mixed);
            let count = |pass, declined| {
                let same = |v: &&Verdict| (v.pass, v.declined) == (pass, declined);
                refused.iter().filter(same).count()
            };
            assert_eq!(
                (count(true, false), count(false, true)),
                (3, 1),
                "{refused:#?}"
            );
            for (single, fault, scenarios) in [
                (Single::None, Fault::RejectBySeqNum, [BusinessReject; 4]),
                (
                    Single::LocalPending,
                    Fault::None,
                    [PendingNewAck, Cancel, CancelReject, ReplaceReject],
                ),
            ] {
                for verdict in verdicts(single, fault, scenarios) {
                    assert!(
                        verdict.pass,
                        "{client:?}/{venue:?} {fault:?}: {}",
                        verdict.reason
                    );
                }
            }
        }
    }
}

#[test]
fn a_fault_of_one_order_fails_that_order_only() {
    for (client, venue) in pairs() {
        let scenarios = [Scenario::PartialFills, Scenario::Cancel, Scenario::Expire];
        let all = set_up(client, venue, 3);
        for seed in 0..20 {
            // Each order has its own OMS, so only the first one drops its fill.
            let mut fleet = Fleet::new([client, venue], Single::DropFill, Fault::None);
            let played = play(&all, &scenarios, &mut fleet, seed, picker(seed));
            let passed: Vec<_> = played.verdicts.iter().map(|v| v.pass).collect();
            assert_eq!(passed, [false, true, true], "{:#?}", played.verdicts);
            assert_eq!(played.open, 0);
        }
    }
}

/// The venue received these orders, so it must close them, also if a check stops their scenario
/// before the first reply.
#[test]
fn a_new_order_that_fails_its_checks_does_not_stay_open() {
    let faults = [
        (Fault::WrongPrice, "Price (44)"),
        (Fault::NoVenueId, "omits ClOrdID (11)"),
        (Fault::UnprintableTerms, "Symbol (55)"),
    ];
    for ((client, venue), (fault, reason)) in pairs().flat_map(|p| faults.map(|f| (p, f))) {
        let all = set_up(client, venue, 3);
        for seed in 0..10 {
            let mut fleet = Fleet::new([client, venue], Single::None, fault);
            let scenarios = [Scenario::FullFill, Scenario::Cancel, Scenario::Expire];
            let played = play(&all, &scenarios, &mut fleet, seed, picker(seed));
            assert_eq!(played.open, 0, "{client:?}/{venue:?} {fault:?} seed {seed}");
            for verdict in played.verdicts {
                assert!(verdict.reason.contains(reason), "{}", verdict.reason);
                assert_eq!(verdict.notes, Vec::<String>::new());
            }
        }
    }
}

/// Two IDs on one message can name two orders. The one that the message is about decides.
#[test]
fn the_id_that_a_message_is_about_names_its_order() {
    let all = set_up(Version::Fix44, Version::Fix44, 2);
    let runs = all.iter().enumerate().map(|(index, options)| {
        let mut run = Run::new(options, Scenario::Cancel, index);
        run.order.client.start(&format!("C{index}"));
        run.order.venue.start(&format!("V{index}"));
        run
    });
    let mut mix = Mix::new(runs.collect(), &mut Rng::new(1, 1), String::new());
    let owner = |mix: &Mix, leg, kind: &str, fields: &[(u32, &str)]| {
        let fields = fields.iter().map(|(t, v)| (*t, (*v).to_owned())).collect();
        let kind = kind.into();
        mix.by_id(leg, &Msg { kind, fields })
    };
    for kind in ["F", "G", "AC"] {
        // A reused ClOrdID must not hide the order that the request is for.
        assert_eq!(
            owner(&mix, Leg::Venue, kind, &[(11, "V0"), (41, "V1")]),
            Some(1)
        );
        assert_eq!(
            owner(&mix, Leg::Venue, kind, &[(11, "V0"), (41, "?")]),
            Some(0)
        );
    }
    assert_eq!(
        owner(&mix, Leg::Client, "8", &[(11, "C1"), (41, "C0")]),
        Some(1)
    );
    assert_eq!(
        owner(&mix, Leg::Client, "8", &[(11, "?"), (41, "C0")]),
        Some(0)
    );
    assert_eq!(owner(&mix, Leg::Client, "j", &[(379, "C1")]), Some(1));
    assert_eq!(owner(&mix, Leg::Client, "8", &[(11, "V1")]), None);

    // A run without a mass cancel has a blank ID for it. A blank ClOrdID names no run.
    assert_eq!(owner(&mix, Leg::Client, "8", &[(11, "")]), None);
    mix.runs[1].order.mass = ("CM".into(), "VM".into());
    assert_eq!(owner(&mix, Leg::Client, "r", &[(11, "CM")]), Some(1));
    assert_eq!(owner(&mix, Leg::Venue, "q", &[(11, "VM")]), Some(1));
    assert_eq!(owner(&mix, Leg::Venue, "q", &[(11, "CM")]), None);

    // Only a business reject to the client names FIXTester's own request by its MsgSeqNum.
    let own = |(tag, value): (u32, &str)| (tag, value.to_owned());
    let request = Msg {
        kind: "F".into(),
        fields: [(34, "7"), (11, "C1")].map(own).to_vec(),
    };
    assert_eq!(mix.sender(Leg::Client, &request), 1);
    assert_eq!(owner(&mix, Leg::Client, "j", &[(45, "7")]), Some(1));
    assert_eq!(owner(&mix, Leg::Client, "3", &[(45, "7")]), None);
    assert_eq!(owner(&mix, Leg::Venue, "j", &[(45, "7")]), None);
}

/// The quantity tells the venue orders apart, so each is another whole number of 10 lots.
#[test]
fn each_order_of_a_mix_gets_its_own_whole_quantity() {
    let mut one = options(Version::Fix44, Version::Fix44);
    one.lot = 5;
    let mut all = vec![one; 4];
    all[2].qty = 150;
    mix::own_quantities(&mut all);
    let quantities: Vec<_> = all.iter().map(|one| one.qty).collect();
    assert_eq!(quantities, [100, 150, 200, 250]);
}

/// A profile that frees the venue's OrderQty would remove what tells the orders apart.
#[test]
fn a_mix_needs_the_quantity_of_the_client_at_the_venue() {
    let allowed = |leg: Leg, rules: &str| {
        let mut all = set_up(Version::Fix44, Version::Fix44, 2);
        all[1].rules[leg.index()] = profile::parse_rules(rules).unwrap();
        mix::check(all.iter()).is_ok()
    };
    assert!(allowed(Leg::Venue, ""));
    assert!(allowed(Leg::Venue, "38=(same)\n44=(any)"));
    assert!(allowed(Leg::Client, "38=(any)"));
    for free in ["38=(any)", "38=500", "38=(present)", "AB:38=(any)"] {
        assert!(!allowed(Leg::Venue, free), "{free}");
    }
}

#[test]
fn a_new_order_that_comes_too_late_is_canceled_with_its_own_terms() {
    for (client, venue) in pairs() {
        let all = set_up(client, venue, 2);
        let runs = [Scenario::FullFill, Scenario::Cancel];
        let runs = runs.iter().zip(&all).enumerate();
        let runs = runs.map(|(index, (scenario, options))| Run::new(options, *scenario, index));
        let mut mix = Mix::new(runs.collect(), &mut Rng::new(1, 1), String::new());
        let sent = mix.poll(0);
        let new = sent.iter().find(|out| out.kind == "D").unwrap();
        assert_eq!(
            mix.poll(1_000)
                .iter()
                .filter(|o| o.leg == Leg::Venue)
                .count(),
            0
        );
        let verdicts = |mix: &Mix<'_>| [mix.verdict(0), mix.verdict(1)];
        let never = |v: &Verdict| {
            v.notes
                .iter()
                .any(|n| n.contains("never reached the venue"))
        };
        assert!(verdicts(&mix).iter().any(|v| !v.pass && never(v)));

        let mut fields = new.fields.clone();
        set(&mut fields, 11, "LATE-1");
        let kind = "D".into();
        mix.received(Leg::Venue, Msg { kind, fields }, 1_100);
        let out = mix.poll(1_100);
        let canceled = out.iter().find(|out| out.leg == Leg::Venue).unwrap();
        let get = |tag| get(&canceled.fields, tag);
        assert_eq!(
            (canceled.kind, get(39), get(151)),
            ("8", Some("4"), Some("0"))
        );
        assert_eq!((get(11), get(55)), (Some("LATE-1"), Some("ACME")));
        assert_eq!(get(38), super::tests::get(&new.fields, 38));
        let on_wire = Msg {
            kind: "8".into(),
            fields: canceled.fields.clone(),
        };
        let owner = mix.sender(Leg::Venue, &on_wire);
        assert!(!verdicts(&mix)[owner].pass && !never(&verdicts(&mix)[owner]));
    }
}

/// A seed in an old report must give the same mix in this build. The numbers are SplitMix64 for
/// the start value 5 << 20 ^ 1.
#[test]
fn a_seed_gives_the_same_mix_in_every_build() {
    let mut rng = Rng::new(5, 1);
    let numbers: Vec<_> = (0..6).map(|_| rng.below(1_000_000)).collect();
    assert_eq!(
        numbers,
        [113_550, 643_268, 97_158, 765_845, 364_671, 116_399]
    );
    let mut items: Vec<_> = (0..8).collect();
    Rng::new(5, 1).shuffle(&mut items);
    assert_eq!(items, [5, 4, 7, 3, 0, 2, 1, 6]);
    assert_eq!(
        mix::rounds((0..7).collect(), 3, 5),
        [vec![1, 3, 2], vec![0, 4], vec![5, 6]]
    );
}

#[test]
fn a_seed_fixes_the_order_of_the_messages_whatever_the_oms_does_first() {
    let scenarios = [
        Scenario::ChainedReplaces,
        Scenario::PartialFills,
        Scenario::CancelAfterPartial,
        Scenario::OrderStatus,
    ];
    let all = set_up(Version::Fix44, Version::Fix42, 4);
    // The IDs of the OMS and the time are not part of the mix.
    let order = |seed, timing| {
        let mut fleet = Fleet::new([Version::Fix44, Version::Fix42], Single::None, Fault::None);
        let played = play(&all, &scenarios, &mut fleet, seed, picker(timing));
        let sent = played.sent.into_iter().map(|(leg, fields)| {
            let id = fields.split("(38, ").nth(1).unwrap_or("status");
            (leg, id.split(')').next().unwrap().to_owned())
        });
        sent.collect::<Vec<_>>()
    };
    let first = order(7, 1);
    for timing in 2..30 {
        assert_eq!(order(7, timing), first);
    }
    assert!((8..12).any(|seed| order(seed, 1) != first));
}

/// Every order in which two orders' messages can pass through the OMS. The relay is correct, so
/// a failure is a false alarm. With a fault, a pass is a miss.
#[test]
fn every_interleaving_of_two_orders_gives_the_right_verdict() {
    let pairs = [
        [Scenario::FullFill, Scenario::CancelDirect],
        [Scenario::VenueReject, Scenario::PartialFills],
        [Scenario::ReplaceDirect, Scenario::CancelReject],
    ];
    let versions = [Version::Fix42, Version::Fix44];
    let mut cases = 0;
    for scenarios in pairs {
        let all = set_up(versions[0], versions[1], 2);
        for (seed, fault) in (0..6).flat_map(|s| [(s, Fault::None), (s, Fault::SwappedClOrdIds)]) {
            // Walks the tree of choices, depth first. `path` holds (choice, number of choices).
            let mut path: Vec<(usize, usize)> = Vec::new();
            loop {
                let mut depth = 0;
                let mut fleet = Fleet::new(versions, Single::None, fault);
                let played = play(&all, &scenarios, &mut fleet, seed, |limit| {
                    if depth == path.len() {
                        path.push((0, limit));
                    }
                    depth += 1;
                    path[depth - 1].0
                });
                path.truncate(depth);
                cases += 1;
                let passed = played.verdicts.iter().filter(|v| v.pass).count();
                let expected = if fault == Fault::None { 2 } else { 0 };
                assert_eq!(passed, expected, "{seed} {path:?} {:#?}", played.verdicts);
                assert_eq!(played.open, 0, "{seed} {path:?}");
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

/// A mix whose orders all wait for their acknowledgement on the client leg, and that message for
/// each of them.
fn waiting_for_new(all: &[Options]) -> (Mix<'_>, Vec<Msg>) {
    let mut acks = Vec::new();
    let runs = all.iter().enumerate().map(|(index, options)| {
        let mut run = Run::new(options, Scenario::Cancel, index);
        run.order.client.start(&format!("C{index}"));
        run.order.venue.start(&format!("V{index}"));
        let report = run.order.apply(script::Reply::Ack);
        let mut fields = run.order.venue_report(
            &report,
            options.client,
            &format!("E{index}"),
            "20260101-00:00:00.000",
        );
        set(&mut fields, 11, &format!("C{index}"));
        set(&mut fields, 37, &format!("OMS-{index}"));
        let kind = report.kind().into();
        acks.push(Msg { kind, fields });
        run.waiting = Some((Wait::Client(Box::new(report)), 60_000));
        run
    });
    let mix = Mix::new(runs.collect(), &mut Rng::new(1, 1), "Round 1 of 1.".into());
    (mix, acks)
}

fn own_words(verdict: &Verdict) -> &str {
    verdict.reason.split("At the same time").next().unwrap()
}

#[test]
fn a_message_with_the_id_of_another_order_names_both_and_blames_neither_twice() {
    for client in VERSIONS {
        let all = set_up(client, Version::Fix44, 3);
        let (mix, acks) = waiting_for_new(&all);
        for (index, ack) in acks.iter().enumerate() {
            assert_eq!(mix.fit(index, Leg::Client, ack, 0), Fit::Yes);
        }
        // The acknowledgement of order 1 has the ClOrdID of order 0.
        let mut wrong = acks[1].clone();
        set(&mut wrong.fields, 11, "C0");

        let (mut mix, _) = waiting_for_new(&all);
        assert_eq!(mix.received(Leg::Client, wrong.clone(), 0), [0, 1]);
        let blamed = mix.verdict(0);
        let own = own_words(&blamed);
        assert!(
            own.contains("has the ID of this order, but it fits the order for 110"),
            "{own}"
        );
        assert!(
            blamed
                .reason
                .contains(" At the same time: the order for 110 (")
        );
        assert!(!blamed.reason.contains("the order for 100"));
        // The order that then misses the message says where it went, but only for this message.
        mix.runs[1].failure = Some("Nothing came.".into());
        let lost = "fits this order but has the ID of the order for 100";
        assert!(own_words(&mix.verdict(1)).contains(lost));
        assert!(!mix.verdict(0).reason.contains("which did not get it"));
        mix.runs[1].step += 1;
        assert!(!mix.verdict(1).reason.contains(lost));

        // An ID that no order has: the order that the message fits answers for it.
        let mut unknown = acks[1].clone();
        set(&mut unknown.fields, 11, "?");
        let (mut mix, _) = waiting_for_new(&all);
        assert_eq!(mix.received(Leg::Client, unknown, 0), [1]);
        assert!(!own_words(&mix.verdict(1)).contains("fits"));

        // What still arrives for a stopped order is no mix-up.
        for declined in [false, true] {
            let (mut mix, _) = waiting_for_new(&all);
            let reason = Some("Stopped.".to_owned());
            if declined {
                mix.runs[0].declined = reason;
            } else {
                mix.runs[0].failure = reason;
            }
            mix.runs[0].waiting = None;
            mix.runs[0].end = Some(60_000);
            mix.runs[0].ignore_rest = true;
            assert_eq!(mix.received(Leg::Client, wrong.clone(), 0), [0]);
            assert_eq!(own_words(&mix.verdict(0)).trim(), "Stopped. Round 1 of 1.");
        }
    }
}

#[test]
fn a_wrong_cum_qty_names_the_orders_that_it_counts() {
    let all = set_up(Version::Fix44, Version::Fix44, 3);
    let (mut mix, _) = waiting_for_new(&all);
    let mut sums = |cum: [u64; 3], leg, kind: &str, actual: &str| {
        for (run, cum) in mix.runs.iter_mut().zip(cum) {
            run.order.cum = cum;
        }
        let fields = vec![(14, actual.to_owned())];
        let kind = kind.into();
        mix.sums(0, leg, &Msg { kind, fields })
    };
    let one = "the order for 110 (Client cancels an open order)";
    let two = "the order for 120 (Client cancels an open order)";
    let is = |name| Some(format!("This is the CumQty of {name}."));
    let includes = |name: &str| Some(format!("This CumQty includes {name}."));
    let mut client = |cum, actual| sums(cum, Leg::Client, "8", actual);
    assert_eq!(client([10, 20, 40], "20"), is(one));
    assert_eq!(client([10, 20, 40], "40"), is(two));
    assert_eq!(client([10, 20, 40], "30"), includes(one));
    assert_eq!(client([10, 20, 40], "50"), includes(two));
    assert_eq!(
        client([10, 20, 40], "70"),
        includes(&format!("{one}, {two}"))
    );
    // Its own CumQty, a sum of nothing, and a number that no order explains.
    for (cum, actual) in [
        ([10, 20, 40], "10"),
        ([20, 20, 0], "20"),
        ([10, 0, 0], "10"),
        ([10, 0, 0], "20"),
        ([10, 20, 40], "45"),
    ] {
        assert_eq!(client(cum, actual), None, "{cum:?} {actual}");
    }
    assert_eq!(sums([10, 20, 40], Leg::Venue, "8", "20"), None);
    assert_eq!(sums([10, 20, 40], Leg::Client, "9", "20"), None);
}

#[test]
fn a_message_that_fits_no_order_goes_to_the_first_that_waits_on_its_leg() {
    let all = set_up(Version::Fix44, Version::Fix44, 3);
    let (mut mix, _) = waiting_for_new(&all);
    mix.runs[0].waiting = Some((Wait::Venue(Request::Cancel), 60_000));
    assert_eq!(mix.stray(Leg::Venue), 0);
    assert_eq!(mix.stray(Leg::Client), 1);
    for run in &mut mix.runs {
        run.waiting = None;
        run.end = Some(1);
    }
    mix.runs[2].end = None;
    assert_eq!(mix.stray(Leg::Client), 2);
}

/// The OMS can tell the client on its own that a request is pending. Nothing else may come while
/// the order waits for the venue leg or for its turn.
#[test]
fn only_an_own_pending_report_is_allowed_out_of_turn() {
    let all = set_up(Version::Fix44, Version::Fix44, 2);
    let (mut mix, acks) = waiting_for_new(&all);
    let mut pending = acks[0].clone();
    set(&mut pending.fields, 150, "6");
    set(&mut pending.fields, 39, "6");
    let client_wait = mix.runs[0].waiting.take();
    for waiting in [None, Some((Wait::Venue(Request::Cancel), 60_000))] {
        mix.runs[0].waiting = waiting;
        assert_eq!(mix.fit(0, Leg::Client, &pending, 0), Fit::Allowed);
        assert_eq!(mix.fit(0, Leg::Client, &acks[0], 0), Fit::No);
    }
    for waiting in [None, client_wait] {
        mix.runs[0].waiting = waiting;
        assert_eq!(mix.fit(0, Leg::Venue, &pending, 0), Fit::No);
    }
}

/// A rejected order can have a placeholder that the next rejected order has too.
#[test]
fn rejected_orders_can_share_an_order_id() {
    let all = set_up(Version::Fix44, Version::Fix44, 2);
    for (exec_type, status, shared) in [
        ("0", "0", true),
        ("8", "8", false),
        ("8", "0", false),
        ("0", "8", false),
    ] {
        let (mut mix, _) = waiting_for_new(&all);
        let mut report = |index: usize| {
            let own = format!("E{index}");
            let fields = [(150, exec_type), (39, status), (37, "REJ"), (17, &own)];
            let fields = fields.map(|(tag, value)| (tag, value.to_owned())).to_vec();
            let kind = "8".into();
            mix.shared_id(index, Leg::Client, &Msg { kind, fields })
        };
        assert_eq!(report(0), None);
        let other = report(1).map(|(other, _)| other);
        assert_eq!(other, shared.then_some(0), "150={exec_type} 39={status}");
    }
}

#[test]
fn only_a_mass_cancel_and_the_faulty_scenarios_run_alone() {
    let all = Scenario::ALL.iter().copied();
    let alone: Vec<_> = all
        .filter(|&one| mix::runs_alone(one) && !one.is_faulty())
        .collect();
    let too_late = [Scenario::CancelTooLate, Scenario::ReplaceTooLate];
    assert_eq!(alone[..2], too_late);
    assert_eq!(alone[2..], [Scenario::OrderMassCancel]);
    let mut faulty = Scenario::ALL.iter().filter(|one| one.is_faulty());
    assert!(faulty.all(|&one| mix::runs_alone(one)));
}
