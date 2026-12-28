#[path = "desk.rs"]
pub(super) mod desk;

use super::*;
use crate::model::Application;
use desk::{Decision, Desk};
use proptest::prelude::*;
use std::collections::HashMap;
use std::fmt::Write as _;

pub(super) const VERSIONS: [Version; 3] = [Version::Fix42, Version::Fix43, Version::Fix44];

pub(super) fn options(client: Version, venue: Version) -> Options {
    Options {
        symbol: "ACME".into(),
        side: "1".into(),
        qty: 100,
        price: "10.25".into(),
        instrument: vec![],
        legs: vec![],
        customer: String::new(),
        trader: String::new(),
        tick: SCALE / 100,
        lot: 1,
        extra: vec![TagValue::new(1, "ACC-1"), TagValue::new(100, "XNAS")],
        venue_extra: vec![],
        faulty_instrument: Some(("BLOCKED".into(), vec![])),
        oms_refuses: None,
        rules: [vec![], vec![]],
        reply_ms: 1_000,
        people_ms: None,
        client,
        venue,
        prefix: "T".into(),
        utc_ms: 1_765_000_000_000,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    None,
    /// The OMS sends its own pending reports to the client.
    LocalPending,
    DropFill,
    WrongCum,
    DuplicateFill,
    NoCancelForward,
    BrokenVenueChain,
    WrongClientOrig,
    StaleIdAfterReplace,
    WrongBustRef,
    SwallowCancelReject,
    ExtraReport,
    WrongAvgPx,
    WrongLeavesAfterRestate,
    ReusedExecId,
    /// The venue request reuses the venue ClOrdID of the live order.
    ReusedVenueId,
    /// An extra pending report reaches the client after the last relay.
    TrailingPending,
    /// The OMS sends a pending report to the venue.
    VenuePending,
    /// The OMS sends its own pending acks and drops the venue's pending reports.
    LocalPendingDropRelay,
}

/// A DMA OMS: it rewrites ClOrdID, OrderID, and ExecID values and converts between the FIX
/// versions of its two legs. A fault breaks one relay rule.
pub(super) struct Oms {
    client: Version,
    venue: Version,
    fault: Fault,
    serial: u32,
    /// Client ClOrdID to venue ClOrdID, and back.
    out: HashMap<String, String>,
    back: HashMap<String, String>,
    /// Venue ExecID to client ExecID and its client ExecType.
    execs: HashMap<String, (String, String)>,
    live: String,
    fills: u32,
    /// The last order state that the OMS relayed to the client.
    state: Vec<(u32, String)>,
    pub(super) desk: Desk,
}

pub(super) fn get(fields: &[(u32, String)], tag: u32) -> Option<&str> {
    fields
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, v)| v.as_str())
}

pub(super) fn set(fields: &mut Vec<(u32, String)>, tag: u32, value: &str) {
    if let Some(field) = fields.iter_mut().find(|(t, _)| *t == tag) {
        value.clone_into(&mut field.1);
    } else {
        fields.push((tag, value.to_owned()));
    }
}

pub(super) fn remove(fields: &mut Vec<(u32, String)>, tag: u32) {
    fields.retain(|(t, _)| *t != tag);
}

impl Oms {
    pub(super) fn new(client: Version, venue: Version, fault: Fault) -> Self {
        Self {
            client,
            venue,
            fault,
            desk: Desk::new(client),
            serial: 0,
            out: HashMap::new(),
            back: HashMap::new(),
            execs: HashMap::new(),
            live: String::new(),
            fills: 0,
            state: vec![
                (55, "ACME".into()),
                (54, "1".into()),
                (14, "0".into()),
                (151, "100".into()),
                (6, "0".into()),
            ],
        }
    }

    fn id(&mut self, kind: &str) -> String {
        self.serial += 1;
        format!("OMS-{kind}{}", self.serial)
    }

    pub(super) fn handle(&mut self, out: &Out) -> Vec<(Leg, Msg)> {
        let meaning = if out.leg == Leg::Venue {
            self.meaning(&out.fields)
        } else {
            ""
        };
        let decision = match out.leg {
            Leg::Client => self.desk.request(out),
            Leg::Venue => self.desk.reply(out, &self.back, meaning),
        };
        let (fields, mut sent) = match decision {
            Decision::Relay(fields) => (Some(fields), vec![]),
            Decision::Done(sent) => (None, sent),
            Decision::Both(fields, sent) => (Some(fields), sent),
        };
        if let Some(fields) = fields {
            let out = Out {
                fields,
                ..out.clone()
            };
            sent.extend(match out.leg {
                Leg::Client => self.request(&out),
                Leg::Venue => self.reply(&out),
            });
        }
        self.desk.sent(&mut sent, meaning);
        for held in self.desk.released() {
            sent.extend(self.handle(&held));
        }
        sent
    }

    #[allow(clippy::too_many_lines)] // One relay rule after another, as an OMS applies them.
    fn request(&mut self, out: &Out) -> Vec<(Leg, Msg)> {
        let mut sent = Vec::new();
        let mut fields = out.fields.clone();
        let client_id = get(&fields, 11).unwrap_or_default().to_owned();
        if out.kind == "H" {
            let mapped = self.out.get(&client_id).cloned().unwrap_or_default();
            set(&mut fields, 11, &mapped);
            return vec![(
                Leg::Venue,
                Msg {
                    kind: out.kind.into(),
                    fields,
                },
            )];
        }
        let venue_id = match get(&out.fields, 41) {
            Some(orig) if self.fault == Fault::ReusedVenueId => {
                self.out.get(orig).cloned().unwrap_or_default()
            }
            _ => self.id("V"),
        };
        self.out.insert(client_id.clone(), venue_id.clone());
        self.back.insert(venue_id.clone(), client_id.clone());
        set(&mut fields, 11, &venue_id);
        if let Some(orig) = get(&out.fields, 41).map(str::to_owned) {
            let mapped = if self.fault == Fault::BrokenVenueChain {
                orig
            } else {
                self.out.get(&orig).cloned().unwrap_or(orig)
            };
            set(&mut fields, 41, &mapped);
        } else if out.kind != "q" {
            self.live.clone_from(&client_id);
        }
        if matches!(
            self.fault,
            Fault::LocalPending | Fault::LocalPendingDropRelay
        ) {
            let status = match out.kind {
                "D" => "A",
                "F" => "6",
                _ => "E",
            };
            let mut local = vec![
                (37, "OMS-ORDER".into()),
                (11, client_id),
                (17, self.id("X")),
                (150, status.into()),
                (39, status.into()),
            ];
            if let Some(orig) = get(&out.fields, 41) {
                local.push((41, orig.to_owned()));
            }
            local.extend(self.state.iter().cloned());
            if self.client == Version::Fix42 {
                local.push((20, "0".into()));
            }
            sent.push((
                Leg::Client,
                Msg {
                    kind: "8".into(),
                    fields: local,
                },
            ));
        }
        if !(self.fault == Fault::NoCancelForward && out.kind == "F") {
            sent.push((
                Leg::Venue,
                Msg {
                    kind: out.kind.into(),
                    fields,
                },
            ));
        }
        if self.fault == Fault::VenuePending {
            let pending = vec![(150, "6".into()), (39, "6".into())];
            sent.push((
                Leg::Venue,
                Msg {
                    kind: "8".into(),
                    fields: pending,
                },
            ));
        }
        sent
    }

    /// A version-neutral execution type: a trade, a bust, a correction, a status, or another code.
    fn meaning(&self, fields: &[(u32, String)]) -> &'static str {
        let exec_type = get(fields, 150).unwrap_or_default();
        if self.venue == Version::Fix42 {
            match get(fields, 20) {
                Some("1") => return "bust",
                Some("2") => return "correct",
                Some("3") => return "status",
                _ if matches!(exec_type, "1" | "2") => return "trade",
                _ => {}
            }
        }
        match exec_type {
            "F" => "trade",
            "H" => "bust",
            "G" => "correct",
            "I" => "status",
            _ => "other",
        }
    }

    #[allow(clippy::too_many_lines)] // One relay rule after another, as an OMS applies them.
    fn reply(&mut self, out: &Out) -> Vec<(Leg, Msg)> {
        let mut fields = out.fields.clone();
        if out.kind == "j" {
            if let Some(vref) = get(&out.fields, 379).map(str::to_owned)
                && let Some(cref) = self.back.get(&vref).cloned()
            {
                set(&mut fields, 379, &cref);
            }
            return vec![(
                Leg::Client,
                Msg {
                    kind: "j".into(),
                    fields,
                },
            )];
        }
        let venue_id = get(&fields, 11).unwrap_or_default().to_owned();
        let mut client_id = self.back.get(&venue_id).cloned().unwrap_or_default();
        if self.fault == Fault::StaleIdAfterReplace && get(&fields, 41).is_none() {
            client_id.clone_from(&self.live);
        }
        set(&mut fields, 11, &client_id);
        if let Some(orig) = get(&out.fields, 41).map(str::to_owned) {
            let mapped = if self.fault == Fault::WrongClientOrig {
                orig
            } else {
                self.back.get(&orig).cloned().unwrap_or(orig)
            };
            set(&mut fields, 41, &mapped);
        }
        set(&mut fields, 37, "OMS-ORDER");
        if out.kind == "r" {
            return vec![(
                Leg::Client,
                Msg {
                    kind: "r".into(),
                    fields,
                },
            )];
        }
        if out.kind == "9" {
            if self.fault == Fault::SwallowCancelReject {
                return vec![];
            }
            return vec![(
                Leg::Client,
                Msg {
                    kind: "9".into(),
                    fields,
                },
            )];
        }
        let meaning = self.meaning(&out.fields);
        let client_exec = if self.fault == Fault::ReusedExecId {
            "OMS-X".to_owned()
        } else {
            self.id("X")
        };
        set(&mut fields, 17, &client_exec);
        let leaves = get(&fields, 151).unwrap_or_default().to_owned();
        let exec_type = match (meaning, self.client) {
            ("trade", Version::Fix42) => if leaves == "0" { "2" } else { "1" }.to_owned(),
            ("trade", _) => "F".into(),
            ("bust" | "correct", Version::Fix42) => self
                .execs
                .get(get(&out.fields, 19).unwrap_or_default())
                .map_or_else(String::new, |(_, t)| t.clone()),
            ("bust", _) => "H".into(),
            ("correct", _) => "G".into(),
            ("status", Version::Fix42) => get(&fields, 39).unwrap_or_default().to_owned(),
            ("status", _) => "I".into(),
            _ => get(&fields, 150).unwrap_or_default().to_owned(),
        };
        if self.fault == Fault::LocalPendingDropRelay && matches!(exec_type.as_str(), "6" | "E") {
            return vec![];
        }
        set(&mut fields, 150, &exec_type);
        if self.client == Version::Fix42 {
            let transaction = match meaning {
                "bust" => "1",
                "correct" => "2",
                "status" => "3",
                _ => "0",
            };
            set(&mut fields, 20, transaction);
            for tag in [31, 32] {
                if get(&fields, tag).is_none() {
                    set(&mut fields, tag, "0");
                }
            }
            remove(&mut fields, 378);
        } else {
            remove(&mut fields, 20);
        }
        if exec_type == "5" {
            let status = if self.client == Version::Fix44 {
                let cum = get(&fields, 14).unwrap_or_default();
                if cum == "0" {
                    "0"
                } else if leaves == "0" {
                    "2"
                } else {
                    "1"
                }
            } else {
                "5"
            };
            set(&mut fields, 39, status);
        }
        if let Some(reference) = get(&out.fields, 19).map(str::to_owned) {
            let mapped = if self.fault == Fault::WrongBustRef {
                reference
            } else {
                self.execs
                    .get(&reference)
                    .map_or_else(String::new, |(e, _)| e.clone())
            };
            set(&mut fields, 19, &mapped);
        }
        let venue_exec = get(&out.fields, 17).unwrap_or_default().to_owned();
        self.execs
            .insert(venue_exec, (client_exec, exec_type.clone()));
        if exec_type == "5" && self.fault != Fault::StaleIdAfterReplace {
            self.live.clone_from(&client_id);
        }
        let first_fill = meaning == "trade" && {
            self.fills += 1;
            self.fills == 1
        };
        match self.fault {
            Fault::DropFill if first_fill => return vec![],
            Fault::WrongCum if first_fill => set(&mut fields, 14, "1"),
            Fault::WrongAvgPx if first_fill => set(&mut fields, 6, "9.99"),
            Fault::WrongLeavesAfterRestate if exec_type == "D" => set(&mut fields, 151, "100"),
            _ => {}
        }
        for tag in [14, 151, 6] {
            if let Some(value) = get(&fields, tag) {
                set(&mut self.state, tag, value);
            }
        }
        let msg = Msg {
            kind: "8".into(),
            fields,
        };
        let mut sent = vec![(Leg::Client, msg.clone())];
        if self.fault == Fault::TrailingPending {
            let pending = vec![(150, "A".into()), (39, "A".into())];
            sent.push((
                Leg::Client,
                Msg {
                    kind: "8".into(),
                    fields: pending,
                },
            ));
        }
        if (self.fault == Fault::DuplicateFill && first_fill)
            || (self.fault == Fault::ExtraReport && exec_type == "0")
        {
            let mut copy = msg;
            if self.fault == Fault::ExtraReport {
                let id = self.id("X");
                set(&mut copy.fields, 17, &id);
            }
            sent.push((Leg::Client, copy));
        }
        sent
    }
}

/// Runs one scenario against the fake OMS. `delays` gives each relayed message a delay in ms.
/// Each leg keeps its own order, as TCP does.
fn simulate(
    options: &Options,
    scenario: Scenario,
    fault: Fault,
    delays: impl FnMut() -> u64,
) -> (Verdict, Vec<Out>) {
    let (verdict, sent, _) = simulate_wire(options, scenario, fault, delays);
    (verdict, sent)
}

/// One message at FIXTester: its time, its leg, whether FIXTester sent it, and its content.
pub(super) type Wire = (u64, Leg, bool, Msg);

pub(super) fn simulate_wire(
    options: &Options,
    scenario: Scenario,
    fault: Fault,
    delays: impl FnMut() -> u64,
) -> (Verdict, Vec<Out>, Vec<Wire>) {
    simulate_change(options, scenario, fault, delays, |_, _, _| {})
}

/// As [`simulate_wire`], with a change to each message that the OMS relays: its leg, its content
/// and its number.
pub(super) fn simulate_change(
    options: &Options,
    scenario: Scenario,
    fault: Fault,
    delays: impl FnMut() -> u64,
    change: impl Fn(Leg, &mut Msg, usize),
) -> (Verdict, Vec<Out>, Vec<Wire>) {
    let oms = Oms::new(options.client, options.venue, fault);
    simulate_oms(options, scenario, oms, delays, change)
}

pub(super) fn simulate_oms(
    options: &Options,
    scenario: Scenario,
    mut oms: Oms,
    mut delays: impl FnMut() -> u64,
    change: impl Fn(Leg, &mut Msg, usize),
) -> (Verdict, Vec<Out>, Vec<Wire>) {
    let mut wire = Vec::new();
    let mut run = Run::new(options, scenario, 0);
    let mut queue: Vec<(u64, usize, Leg, Msg)> = Vec::new();
    let mut last = [0_u64; 2];
    let mut order = 0;
    let mut sent = Vec::new();
    let mut now = 0;
    while !run.done(now) {
        for out in run.poll(now) {
            let version = [options.client, options.venue][out.leg.index()];
            // A message that FIXTester cannot send stops the whole run.
            let message = Application::scripted(version, out.kind, out.fields.clone());
            assert!(
                message.is_ok(),
                "{scenario:?}: {:?} {message:?}",
                out.fields
            );
            let msg = Msg {
                kind: out.kind.into(),
                fields: out.fields.clone(),
            };
            wire.push((now, out.leg, true, msg));
            for (leg, mut msg) in oms.handle(&out) {
                let at = (now + 1 + delays()).max(last[leg.index()]);
                last[leg.index()] = at;
                order += 1;
                change(leg, &mut msg, order);
                queue.push((at, order, leg, msg));
            }
            sent.push(out);
        }
        queue.sort_by_key(|(at, order, ..)| (*at, *order));
        while queue.first().is_some_and(|(at, ..)| *at <= now) {
            let (_, _, leg, msg) = queue.remove(0);
            wire.push((now, leg, false, msg.clone()));
            run.received(leg, msg);
        }
        if run.done(now) {
            break;
        }
        now += 1;
        assert!(now < 100_000, "{scenario:?} did not finish");
    }
    (run.verdict(), sent, wire)
}

fn verdict(client: Version, venue: Version, scenario: Scenario, fault: Fault) -> Verdict {
    simulate(&options(client, venue), scenario, fault, || 0).0
}

#[test]
fn faithful_dma_relay_passes_every_scenario_in_every_version_pair() {
    for client in VERSIONS {
        for venue in VERSIONS {
            for scenario in Scenario::ALL {
                if scenario.requires_fix43()
                    && (client == Version::Fix42 || venue == Version::Fix42)
                {
                    continue;
                }
                let v = verdict(client, venue, scenario, Fault::None);
                assert!(v.pass, "{client:?}/{venue:?} {scenario:?}: {}", v.reason);
                assert!(v.notes.is_empty(), "{scenario:?}: {:?}", v.notes);
            }
        }
    }
}

#[test]
fn every_relay_fault_fails_a_scenario() {
    let table = [
        (Fault::DropFill, Scenario::FullFill, "No ExecutionReport"),
        (
            Fault::WrongCum,
            Scenario::PartialFills,
            "ExecutionReport on the client leg: CumQty (14)",
        ),
        (
            Fault::DuplicateFill,
            Scenario::PartialFills,
            "CumQty (14) is \"30\"",
        ),
        (Fault::DuplicateFill, Scenario::FullFill, "Unexpected 35=8"),
        (Fault::ReusedExecId, Scenario::FullFill, "ExecID (17)"),
        (
            Fault::NoCancelForward,
            Scenario::Cancel,
            "No OrderCancelRequest on the venue leg",
        ),
        (
            Fault::BrokenVenueChain,
            Scenario::Replace,
            "OrderCancelReplaceRequest on the venue leg: OrigClOrdID (41)",
        ),
        (Fault::WrongClientOrig, Scenario::Cancel, "OrigClOrdID (41)"),
        (
            Fault::WrongClientOrig,
            Scenario::CancelReject,
            "OrderCancelReject on the client leg: OrigClOrdID (41)",
        ),
        (
            Fault::ReusedVenueId,
            Scenario::Cancel,
            "The venue OrderCancelRequest reuses or omits ClOrdID (11)",
        ),
        (
            Fault::VenuePending,
            Scenario::NewAck,
            "Unexpected 35=8 150=6 39=6 on the venue leg after the last step",
        ),
        (
            Fault::StaleIdAfterReplace,
            Scenario::ReplaceAfterPartial,
            "ClOrdID (11)",
        ),
        (Fault::WrongBustRef, Scenario::TradeBust, "ExecRefID (19)"),
        (
            Fault::SwallowCancelReject,
            Scenario::CancelReject,
            "No OrderCancelReject",
        ),
        (Fault::ExtraReport, Scenario::NewAck, "Unexpected 35=8"),
        (Fault::WrongAvgPx, Scenario::FullFill, "AvgPx (6)"),
        (
            Fault::WrongLeavesAfterRestate,
            Scenario::Restate,
            "LeavesQty (151)",
        ),
    ];
    for (fault, scenario, reason) in table {
        for (client, venue) in [
            (Version::Fix44, Version::Fix44),
            (Version::Fix42, Version::Fix44),
        ] {
            let v = verdict(client, venue, scenario, fault);
            assert!(!v.pass, "{fault:?} passed {scenario:?}");
            assert!(v.reason.contains(reason), "{fault:?}: {}", v.reason);
        }
    }
}

#[test]
fn a_fill_fault_fails_every_scenario_that_relays_a_fill() {
    for scenario in Scenario::ALL {
        let fills = scenario
            .steps()
            .iter()
            .any(|s| matches!(s, Step::Venue(script::Reply::Fill(_))));
        let v = verdict(Version::Fix44, Version::Fix44, scenario, Fault::WrongCum);
        assert_eq!(v.pass, !fills, "{scenario:?}: {}", v.reason);
    }
}

#[test]
fn local_pending_acks_are_notes_and_other_extras_fail() {
    for scenario in [
        Scenario::NewAck,
        Scenario::Cancel,
        Scenario::FillWhileReplacePending,
    ] {
        let v = verdict(
            Version::Fix44,
            Version::Fix42,
            scenario,
            Fault::LocalPending,
        );
        assert!(v.pass, "{scenario:?}: {}", v.reason);
        assert!(!v.notes.is_empty(), "{scenario:?} has no note");
    }
    let v = verdict(
        Version::Fix44,
        Version::Fix44,
        Scenario::NewAck,
        Fault::ExtraReport,
    );
    assert!(
        !v.pass && v.reason.contains("after the last step"),
        "{}",
        v.reason
    );
}

#[test]
fn missing_reply_fails_at_the_deadline() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::new(&options, Scenario::NewAck, 0);
    let out = run.poll(0);
    assert_eq!(out.len(), 1);
    assert_eq!((out[0].leg, out[0].kind), (Leg::Client, "D"));
    assert_eq!(run.poll(999), vec![]);
    assert!(!run.done(999));
    assert_eq!(run.poll(1_000), vec![]);
    let v = run.verdict();
    assert!(!v.pass);
    assert_eq!(
        v.reason,
        "No NewOrderSingle on the venue leg within 1000 ms."
    );
    assert!(!run.done(1_000 + SETTLE_MS - 1));
    assert!(run.done(1_000 + SETTLE_MS));
}

#[test]
fn session_messages_never_reach_a_scenario() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::new(&options, Scenario::NewAck, 0);
    run.poll(0);
    for kind in ADMIN {
        run.received(
            Leg::Venue,
            Msg {
                kind: kind.into(),
                fields: vec![],
            },
        );
    }
    run.received(
        Leg::Venue,
        Msg {
            kind: "3".into(),
            fields: vec![(45, "2".into())],
        },
    );
    run.poll(1);
    let v = run.verdict();
    assert!(!v.pass);
    assert!(
        v.reason.starts_with("Unexpected 35=3 on the venue leg"),
        "{}",
        v.reason
    );
}

fn wire(version: Version, out: &Out) -> Vec<u8> {
    let mut encoder = fix_codec::Encoder::new(crate::model::MESSAGE_MAX);
    let mut body = encoder.start(out.kind.as_bytes());
    body.field(49, b"A")
        .field(56, b"B")
        .field_u64(34, 2)
        .field(52, b"20261216-10:00:00.000");
    for (tag, value) in &out.fields {
        body.field(*tag, value.as_bytes());
    }
    body.finish(version.begin_string().as_bytes())
        .unwrap()
        .to_vec()
}

/// Checks one message that the suite sends with the send path and with FIXReagent.
pub(super) fn assert_valid_fix(version: Version, out: &Out, name: &str) {
    assert!(Application::scripted(version, out.kind, out.fields.clone()).is_ok());
    let reagent = fixreagent::Version::ALL
        .into_iter()
        .find(|v| v.begin_string() == version.begin_string())
        .unwrap();
    let bytes = wire(version, out);
    let profile = fixreagent::Profile::standard(reagent);
    let analysis = profile.validate(fixreagent::Input::wire(&bytes));
    let failures: Vec<_> = analysis
        .findings
        .iter()
        .filter(|f| f.outcome == fixreagent::Outcome::Fail)
        .map(|f| format!("{} {:?} {}", f.rule, f.tag, f.expected))
        .collect();
    assert!(
        failures.is_empty(),
        "{version:?} {name} 35={}: {failures:?}",
        out.kind
    );
}

/// The two orders that break the FIX dictionary, and only these.
pub(super) fn invalid_on_purpose(scenario: Scenario, out: &Out) -> bool {
    out.kind == "D"
        && match scenario {
            Scenario::MissingSide => get(&out.fields, 54).is_none(),
            Scenario::UnknownOrdType => get(&out.fields, 40) == Some("Z"),
            _ => false,
        }
}

#[test]
fn suite_messages_are_valid_fix_in_every_version() {
    for client in VERSIONS {
        for venue in VERSIONS {
            let options = options(client, venue);
            for scenario in Scenario::ALL {
                if scenario.requires_fix43()
                    && (client == Version::Fix42 || venue == Version::Fix42)
                {
                    continue;
                }
                for out in simulate(&options, scenario, Fault::None, || 0).1 {
                    let version = match out.leg {
                        Leg::Client => client,
                        Leg::Venue => venue,
                    };
                    if !invalid_on_purpose(scenario, &out) {
                        assert_valid_fix(version, &out, &format!("{scenario:?}"));
                    }
                }
            }
        }
    }
}

#[test]
fn options_reject_inexact_quantities_and_managed_tags() {
    let mut o = options(Version::Fix44, Version::Fix44);
    assert!(o.check().is_ok());
    o.qty = 10;
    assert!(o.check().is_ok());
    for qty in [0, 105] {
        o.qty = qty;
        assert!(o.check().is_err(), "{qty}");
    }
    o.qty = 100;
    o.price = "0".into();
    assert!(o.check().is_err());
    o.price = "10.25".into();
    o.qty = 100;
    o.extra.push(TagValue::new(44, "1"));
    assert!(o.check().is_err());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn cross_leg_interleaving_never_changes_the_verdict(
        seed in any::<u64>(),
        index in 0..Scenario::ALL.len(),
        fault in prop::sample::select(vec![Fault::None, Fault::LocalPending, Fault::DuplicateFill, Fault::WrongCum]),
    ) {
        let scenario = Scenario::ALL[index];
        let options = options(Version::Fix44, Version::Fix43);
        let mut state = seed | 1;
        let delays = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % 40
        };
        let random = simulate(&options, scenario, fault, delays).0;
        let fixed = simulate(&options, scenario, fault, || 0).0;
        prop_assert_eq!(random.pass, fixed.pass, "{:?} {:?}: {} / {}", scenario, fault, random.reason, fixed.reason);
    }
}

/// Each message the suite sends, as a short string: requests show terms, venue reports show
/// ExecType/OrdStatus, OrderQty, CumQty/LeavesQty, AvgPx, the last fill, and references.
fn transcript(client: Version, venue: Version, scenario: Scenario) -> Vec<String> {
    let outs = simulate(&options(client, venue), scenario, Fault::None, || 0).1;
    let mut execs: Vec<String> = Vec::new();
    let mut lines = Vec::new();
    for out in &outs {
        let f = &out.fields;
        let g = |tag| get(f, tag).unwrap_or("-");
        let mut text = match (out.leg, out.kind) {
            (Leg::Client, "F") => format!("F {}", g(38)),
            (Leg::Client, kind) => format!("{kind} {}@{}", g(38), g(44)),
            (Leg::Venue, "9") => format!("9 {}/{} r{}", g(434), g(39), g(102)),
            (Leg::Venue, _) => format!(
                "{}/{} {} {}/{} @{}",
                g(150),
                g(39),
                g(38),
                g(14),
                g(151),
                g(6)
            ),
        };
        if out.leg == Leg::Venue && out.kind == "8" && get(f, 32).is_some() {
            let _ = write!(text, " last {}@{}", g(32), g(31));
        }
        if get(f, 41).is_some() {
            text.push_str(" orig");
        }
        if out.leg == Leg::Venue && get(f, 58).is_some() {
            text.push_str(" txt");
        }
        if let Some(reference) = get(f, 19) {
            text.push_str(if execs.iter().any(|e| e == reference) {
                " ref"
            } else {
                " badref"
            });
        }
        if let Some(transaction) = get(f, 20) {
            let _ = write!(text, " t{transaction}");
        }
        if let Some(reason) = get(f, 378) {
            let _ = write!(text, " why{reason}");
        }
        if let Some(exec) = get(f, 17) {
            execs.push(exec.to_owned());
        }
        lines.push(text);
    }
    lines
}

#[test]
#[allow(clippy::too_many_lines)] // One row for each scenario.
fn venue_reports_match_a_hand_computed_order_book() {
    const D: &str = "D 100@10.25";
    const ACK: &str = "0/0 100 0/100 @0";
    const ALL: &str = "F/2 100 100/0 @10.25 last 100@10.25";
    const F40: &str = "F/1 100 40/60 @10.25 last 40@10.25";
    const F50: &str = "F/1 100 50/50 @10.25 last 50@10.25";
    let table: [(Scenario, &[&str]); 19] = [
        (Scenario::NewAck, &[D, ACK]),
        (Scenario::FullFill, &[D, ACK, ALL]),
        (
            Scenario::PartialFills,
            &[
                D,
                ACK,
                "F/1 100 30/70 @10.25 last 30@10.25",
                "F/1 100 60/40 @10.25 last 30@10.25",
                "F/2 100 100/0 @10.25 last 40@10.25",
            ],
        ),
        (Scenario::VenueReject, &[D, "8/8 100 0/0 @0 txt"]),
        (
            Scenario::Cancel,
            &[
                D,
                ACK,
                "F 100 orig",
                "6/6 100 0/100 @0 orig",
                "4/4 100 0/0 @0 orig",
            ],
        ),
        (
            Scenario::CancelAfterPartial,
            &[
                D,
                ACK,
                F40,
                "F 100 orig",
                "6/6 100 40/60 @10.25 orig",
                "4/4 100 40/0 @10.25 orig",
            ],
        ),
        (
            Scenario::CancelReject,
            &[D, ACK, "F 100 orig", "9 1/0 r2 orig txt", ALL],
        ),
        (
            Scenario::CancelTooLate,
            &[D, ACK, ALL, "F 100 orig", "9 1/2 r0 orig txt"],
        ),
        (
            Scenario::Replace,
            &[
                D,
                ACK,
                "G 150@10.25 orig",
                "E/E 100 0/100 @0 orig",
                "5/0 150 0/150 @0 orig",
            ],
        ),
        (
            Scenario::ReplaceAfterPartial,
            &[
                D,
                ACK,
                F40,
                "G 100@10.26 orig",
                "E/E 100 40/60 @10.25 orig",
                "5/1 100 40/60 @10.25 orig",
                "F/2 100 100/0 @10.256 last 60@10.26",
            ],
        ),
        (
            Scenario::ReplaceReject,
            &[D, ACK, "G 150@10.25 orig", "9 2/0 r2 orig txt", ALL],
        ),
        (
            Scenario::FillWhileCancelPending,
            &[
                D,
                ACK,
                "F 100 orig",
                "6/6 100 0/100 @0 orig",
                "F/6 100 40/60 @10.25 last 40@10.25",
                "4/4 100 40/0 @10.25 orig",
            ],
        ),
        (
            Scenario::FillWhileReplacePending,
            &[
                D,
                ACK,
                "G 150@10.25 orig",
                "E/E 100 0/100 @0 orig",
                "F/E 100 40/60 @10.25 last 40@10.25",
                "5/1 150 40/110 @10.25 orig",
            ],
        ),
        (
            Scenario::UnsolicitedCancel,
            &[D, ACK, F40, "4/4 100 40/0 @10.25"],
        ),
        (Scenario::DoneForDay, &[D, ACK, F40, "3/3 100 40/0 @10.25"]),
        (Scenario::Expire, &[D, ACK, "C/C 100 0/0 @0"]),
        (Scenario::Restate, &[D, ACK, "D/0 80 0/80 @0 why4"]),
        (
            Scenario::TradeBust,
            &[
                D,
                ACK,
                "F/1 100 30/70 @10.25 last 30@10.25",
                "F/1 100 50/50 @10.25 last 20@10.25",
                "H/1 100 30/70 @10.25 ref",
            ],
        ),
        (
            Scenario::TradeCorrect,
            &[D, ACK, F50, "G/1 100 50/50 @10.26 last 50@10.26 ref"],
        ),
    ];
    for (scenario, expected) in table {
        assert_eq!(
            transcript(Version::Fix44, Version::Fix44, scenario),
            expected,
            "{scenario:?}"
        );
    }
}

#[test]
fn fix42_venue_reports_use_fill_types_transactions_and_replace_status() {
    const D: &str = "D 100@10.25";
    const ACK: &str = "0/0 100 0/100 @0 last 0@0 t0";
    const F50: &str = "1/1 100 50/50 @10.25 last 50@10.25 t0";
    let table: [(Scenario, &[&str]); 5] = [
        (
            Scenario::FullFill,
            &[D, ACK, "2/2 100 100/0 @10.25 last 100@10.25 t0"],
        ),
        (
            Scenario::Replace,
            &[
                D,
                ACK,
                "G 150@10.25 orig",
                "E/E 100 0/100 @0 last 0@0 orig t0",
                "5/5 150 0/150 @0 last 0@0 orig t0",
            ],
        ),
        (
            Scenario::TradeBust,
            &[
                D,
                ACK,
                "1/1 100 30/70 @10.25 last 30@10.25 t0",
                "1/1 100 50/50 @10.25 last 20@10.25 t0",
                "1/1 100 30/70 @10.25 last 0@0 ref t1",
            ],
        ),
        (
            Scenario::TradeCorrect,
            &[D, ACK, F50, "1/1 100 50/50 @10.26 last 50@10.26 ref t2"],
        ),
        (
            Scenario::Restate,
            &[D, ACK, "D/0 80 0/80 @0 last 0@0 t0 why4"],
        ),
    ];
    for (scenario, expected) in table {
        assert_eq!(
            transcript(Version::Fix44, Version::Fix42, scenario),
            expected,
            "{scenario:?}"
        );
    }
}

#[test]
fn fix42_bust_of_a_completing_fill_reports_a_full_fill_type() {
    let mut order = order::Order::new(
        &options(Version::Fix42, Version::Fix42),
        10 * SCALE,
        Scenario::NewAck.spec(),
        None,
        "V".into(),
    );
    order.apply(script::Reply::Ack);
    order.apply(script::Reply::Fill(script::Part::Rest));
    let bust = order.apply(script::Reply::Bust);
    assert_eq!(bust.exec_type(Version::Fix42, &order.fills), "2");
    assert_eq!(bust.exec_type(Version::Fix44, &order.fills), "H");
}

#[test]
fn trailing_pending_reports_are_notes_only_on_the_client_leg() {
    let v = verdict(
        Version::Fix44,
        Version::Fix44,
        Scenario::NewAck,
        Fault::TrailingPending,
    );
    assert!(v.pass, "{}", v.reason);
    assert_eq!(v.notes.len(), 1, "{:?}", v.notes);
}

#[test]
fn a_report_with_a_foreign_message_type_is_unexpected() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::new(&options, Scenario::NewAck, 0);
    let order = run.poll(0).remove(0);
    let mut fields = order.fields.clone();
    set(&mut fields, 11, "OMS-1");
    run.received(
        Leg::Venue,
        Msg {
            kind: "D".into(),
            fields,
        },
    );
    let ack = run.poll(1).remove(0);
    let mut mirror = ack.fields.clone();
    set(&mut mirror, 11, get(&order.fields, 11).unwrap());
    run.received(
        Leg::Client,
        Msg {
            kind: "j".into(),
            fields: mirror,
        },
    );
    run.poll(2);
    let v = run.verdict();
    assert!(
        v.reason.starts_with("Unexpected 35=j ") && v.reason.contains(" on the client leg while"),
        "{}",
        v.reason
    );
}

#[test]
fn requests_carry_transact_time_and_dictionary_tags_only() {
    let mut o = options(Version::Fix42, Version::Fix44);
    o.extra.push(TagValue::new(5001, "DESK"));
    let mut run = Run::new(&o, Scenario::Cancel, 0);
    let new = run.poll(5).remove(0);
    let mut buffer = [0; 21];
    let time = fix_codec::write_utc_timestamp(fix_codec::UtcMillis(o.utc_ms + 5), &mut buffer);
    assert_eq!(get(&new.fields, 60).map(str::as_bytes), Some(time));
    for tag in [1, 100, 5001] {
        assert!(get(&new.fields, tag).is_some(), "D lacks {tag}");
    }
    let oms_id = "OMS-1";
    let mut fields = new.fields.clone();
    set(&mut fields, 11, oms_id);
    run.received(
        Leg::Venue,
        Msg {
            kind: "D".into(),
            fields,
        },
    );
    let ack = run.poll(6).remove(0);
    let mut mirror = ack.fields.clone();
    set(&mut mirror, 11, get(&new.fields, 11).unwrap());
    set(&mut mirror, 150, "0");
    set(&mut mirror, 20, "0");
    run.received(
        Leg::Client,
        Msg {
            kind: "8".into(),
            fields: mirror,
        },
    );
    let cancel = run.poll(7).remove(0);
    assert_eq!(cancel.kind, "F");
    assert!(
        get(&cancel.fields, 100).is_none(),
        "FIX 4.2 F does not define 100"
    );
    assert_eq!(get(&cancel.fields, 5001), Some("DESK"));
}

#[test]
fn parse_reads_the_message_type_and_body() {
    let out = Out {
        leg: Leg::Client,
        kind: "D",
        fields: vec![(11, "A".into()), (55, "ACME".into())],
    };
    let msg = Msg::parse(Version::Fix44, &wire(Version::Fix44, &out)).unwrap();
    assert_eq!(msg.kind, "D");
    assert_eq!((msg.get(11), msg.get(55)), (Some("A"), Some("ACME")));
    assert_eq!(Msg::parse(Version::Fix44, b"8=FIX.4.4|garbage"), None);
}

#[test]
fn only_a_pending_exec_type_with_a_pending_status_is_local() {
    let msg = |exec: &str, status: &str| Msg {
        kind: "8".into(),
        fields: vec![(150, exec.into()), (39, status.into())],
    };
    assert!(msg("6", "6").local_pending());
    assert!(!msg("F", "6").local_pending());
    assert!(!msg("6", "1").local_pending());
}

#[test]
fn a_passing_scenario_ends_one_settle_window_after_its_last_reply() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::new(&options, Scenario::NewAck, 0);
    let order = run.poll(0).remove(0);
    let mut fields = order.fields.clone();
    set(&mut fields, 11, "OMS-1");
    run.received(
        Leg::Venue,
        Msg {
            kind: "D".into(),
            fields,
        },
    );
    let ack = run.poll(1).remove(0);
    let mut mirror = ack.fields.clone();
    set(&mut mirror, 11, get(&order.fields, 11).unwrap());
    run.received(
        Leg::Client,
        Msg {
            kind: "8".into(),
            fields: mirror,
        },
    );
    assert_eq!(run.poll(2), vec![]);
    assert!(!run.done(2 + SETTLE_MS - 1));
    assert!(run.done(2 + SETTLE_MS));
    assert!(run.verdict().pass, "{}", run.verdict().reason);
}

#[test]
fn a_local_pending_ack_never_stands_in_for_a_dropped_relay() {
    for (scenario, awaited) in [
        (Scenario::Cancel, "No ExecutionReport Pending cancel"),
        (Scenario::Replace, "No ExecutionReport Pending replace"),
        (
            Scenario::FillWhileCancelPending,
            "No ExecutionReport Pending cancel",
        ),
    ] {
        let v = verdict(
            Version::Fix44,
            Version::Fix44,
            scenario,
            Fault::LocalPendingDropRelay,
        );
        assert!(!v.pass, "{scenario:?} passed");
        assert!(v.reason.starts_with(awaited), "{scenario:?}: {}", v.reason);
    }
}

/// The two recordings that Workstation would hold after one scenario.
fn correlate_scenario(
    client: Version,
    venue: Version,
    scenario: Scenario,
    fault: Fault,
) -> Vec<crate::counterparty::Problem> {
    let (_, _, wire) = simulate_wire(&options(client, venue), scenario, fault, || 0);
    correlate_wire(client, venue, wire)
}

/// The problems that the saved history of these messages gives.
pub(super) fn correlate_wire(
    client: Version,
    venue: Version,
    wire: Vec<Wire>,
) -> Vec<crate::counterparty::Problem> {
    use fixreagent::{Flow, Policy, Profile, RecordedMessage, Recording};
    let of = |version: Version| match version {
        Version::Fix42 => fixreagent::Version::Fix42,
        Version::Fix43 => fixreagent::Version::Fix43,
        Version::Fix44 => fixreagent::Version::Fix44,
    };
    let mut legs = [client, venue]
        .map(|v| Recording::new(&Profile::standard(of(v)), Policy::default(), 0, vec![]));
    for (at, leg, sent, msg) in wire {
        let mut body = format!("35={}\x01", msg.kind);
        for (tag, value) in &msg.fields {
            let _ = write!(body, "{tag}={value}\x01");
        }
        let version = if leg == Leg::Client { client } else { venue };
        let raw = format!("8={}\x019={}\x01{body}", version.begin_string(), body.len());
        let sum = raw.bytes().fold(0u8, u8::wrapping_add);
        let flow = if sent { Flow::Sent } else { Flow::Received };
        let bytes = format!("{raw}10={sum:03}\x01").into_bytes();
        legs[leg.index()]
            .push_message(at, RecordedMessage::wire(flow, bytes))
            .unwrap();
    }
    let scope = crate::counterparty::dma::Scope {
        client,
        venue,
        cut: None,
    };
    crate::counterparty::dma::correlate(&legs[0], &legs[1], scope)
}

#[test]
fn saved_history_of_a_faithful_relay_has_no_dma_problems() {
    for client in VERSIONS {
        for venue in VERSIONS {
            for scenario in Scenario::ALL {
                // Saved history cannot know that a side was wrong on purpose.
                let skipped =
                    scenario.requires_fix43() && [client, venue].contains(&Version::Fix42);
                if skipped || scenario.is_faulty() {
                    continue;
                }
                let found = correlate_scenario(client, venue, scenario, Fault::None);
                assert!(
                    found.is_empty(),
                    "{client:?}/{venue:?} {scenario:?}: {found:?}"
                );
            }
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One row for each fault.
fn saved_history_shows_every_relay_fault() {
    for (fault, scenario, rule) in [
        (
            Fault::DropFill,
            Scenario::PartialFills,
            "dma.unrelayed_reply",
        ),
        (
            Fault::WrongCum,
            Scenario::PartialFills,
            "dma.state_mismatch",
        ),
        (
            Fault::DuplicateFill,
            Scenario::FullFill,
            "dma.duplicate_relay",
        ),
        (
            Fault::ReusedExecId,
            Scenario::FullFill,
            "dma.duplicate_relay",
        ),
        (
            Fault::NoCancelForward,
            Scenario::Cancel,
            "dma.unforwarded_request",
        ),
        (
            Fault::BrokenVenueChain,
            Scenario::Replace,
            "dma.clordid_chain",
        ),
        (
            Fault::WrongClientOrig,
            Scenario::CancelReject,
            "dma.clordid_chain",
        ),
        (Fault::ReusedVenueId, Scenario::Cancel, "dma.clordid_chain"),
        (
            Fault::VenuePending,
            Scenario::NewAck,
            "dma.unsolicited_venue_request",
        ),
        (
            Fault::StaleIdAfterReplace,
            Scenario::ReplaceAfterPartial,
            "dma.clordid_chain",
        ),
        (
            Fault::WrongBustRef,
            Scenario::TradeBust,
            "dma.state_mismatch",
        ),
        (
            Fault::SwallowCancelReject,
            Scenario::CancelReject,
            "dma.unrelayed_reply",
        ),
        (Fault::ExtraReport, Scenario::NewAck, "dma.duplicate_relay"),
        (Fault::WrongAvgPx, Scenario::FullFill, "dma.state_mismatch"),
        (
            Fault::WrongLeavesAfterRestate,
            Scenario::Restate,
            "dma.state_mismatch",
        ),
        (Fault::LocalPending, Scenario::Cancel, "dma.local_pending"),
    ] {
        for client in [Version::Fix44, Version::Fix42] {
            let found = correlate_scenario(client, Version::Fix44, scenario, fault);
            assert!(
                found.iter().any(|p| p.rule == rule),
                "{fault:?} {client:?}: {found:?}"
            );
        }
    }
}

/// Plays one scenario against scripted OMS output: each reply names the FIXTester message
/// kind that triggers it, its leg, and its content.
fn scripted(
    scenario: Scenario,
    mut oms: impl FnMut(&Out) -> Vec<(Leg, &'static str, Vec<(u32, String)>)>,
) -> Verdict {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::new(&options, scenario, 0);
    let mut now = 0;
    while !run.done(now) {
        for out in run.poll(now) {
            for (leg, kind, fields) in oms(&out) {
                let kind = kind.into();
                run.received(leg, Msg { kind, fields });
            }
        }
        now += 1;
    }
    run.verdict()
}

fn with(out: &Out, changes: &[(u32, &str)]) -> Vec<(u32, String)> {
    let mut fields = out.fields.clone();
    for (tag, value) in changes {
        set(&mut fields, *tag, value);
    }
    fields
}

#[test]
fn a_request_that_the_oms_refuses_is_declined_with_its_text() {
    for (kind, fields) in [
        ("j", vec![(372, "D".into()), (58, "No tag 59".into())]),
        (
            "8",
            vec![
                (11, "T-0-C1".into()),
                (150, "8".into()),
                (58, "No tag 59".into()),
            ],
        ),
    ] {
        let v = scripted(Scenario::FokFill, |_| {
            vec![(Leg::Client, kind, fields.clone())]
        });
        assert!(v.declined && !v.pass, "{v:?}");
        assert!(v.reason.contains("No tag 59"), "{}", v.reason);
    }
    // A reject of another order is no answer, and the timeout says what the client got.
    let v = scripted(Scenario::FokFill, |_| {
        vec![(
            Leg::Client,
            "j",
            vec![(372, "D".into()), (379, "OTHER".into())],
        )]
    });
    assert!(!v.declined && !v.pass);
    assert!(
        v.reason.contains("The client received 35=j"),
        "{}",
        v.reason
    );
    // An order that reaches the venue as well was not refused.
    let v = scripted(Scenario::FokFill, |out| {
        if out.leg == Leg::Venue {
            return vec![];
        }
        vec![
            (Leg::Venue, "D", with(out, &[(11, "V1")])),
            (Leg::Client, "j", vec![(372, "D".into())]),
        ]
    });
    assert!(!v.declined && !v.pass, "{v:?}");
}

#[test]
fn an_oms_can_report_new_before_an_immediate_fill() {
    let relay = |cum: &'static str| {
        move |out: &Out| {
            if out.leg == Leg::Client {
                return vec![(Leg::Venue, "D", with(out, &[(11, "V1")]))];
            }
            let new = [(11, "T-0-C1"), (17, "N1"), (150, "0"), (39, "0"), (14, cum)];
            vec![
                (Leg::Client, "8", with(out, &new)),
                (Leg::Client, "8", with(out, &[(11, "T-0-C1"), (17, "X1")])),
            ]
        }
    };
    let v = scripted(Scenario::DirectFill, relay("0"));
    assert!(v.pass && v.notes.len() == 1, "{v:?}");
    assert!(!scripted(Scenario::DirectFill, relay("5")).pass);
}

#[test]
fn an_oms_can_turn_a_business_reject_into_an_order_reject() {
    let relay = |status: &'static str| {
        move |out: &Out| {
            if out.leg == Leg::Client {
                return vec![(Leg::Venue, "D", with(out, &[(11, "V1")]))];
            }
            let reject = [
                (11, "T-0-C1"),
                (150, "8"),
                (39, status),
                (14, "0"),
                (151, "0"),
            ];
            vec![(Leg::Client, "8", with(out, &reject))]
        }
    };
    let v = scripted(Scenario::BusinessReject, relay("8"));
    assert!(v.pass && v.notes.len() == 1, "{v:?}");
    assert!(!scripted(Scenario::BusinessReject, relay("0")).pass);
}

#[test]
fn an_oms_can_answer_a_status_request_with_the_right_state() {
    let relay = |cum: &'static str| {
        let mut fill = Vec::new();
        move |out: &Out| match (out.leg, out.kind) {
            (Leg::Client, "H") => {
                let mut status = fill.clone();
                for (tag, value) in [(150, "I"), (17, "0"), (14, cum)] {
                    set(&mut status, tag, value);
                }
                vec![(Leg::Client, "8", status)]
            }
            (Leg::Client, _) => vec![(Leg::Venue, "D", with(out, &[(11, "V1")]))],
            (Leg::Venue, _) => {
                let exec = format!("X{}", get(&out.fields, 17).unwrap());
                fill = with(out, &[(11, "T-0-C1"), (17, &exec)]);
                vec![(Leg::Client, "8", fill.clone())]
            }
        }
    };
    let v = scripted(Scenario::OrderStatus, relay("40"));
    assert!(v.pass && v.notes.len() == 1, "{v:?}");
    assert!(!scripted(Scenario::OrderStatus, relay("0")).pass);
}

#[test]
fn an_oms_status_query_of_its_own_order_is_a_note() {
    let relay = |id: &'static str| {
        move |out: &Out| {
            if out.leg == Leg::Client {
                return vec![(Leg::Venue, "D", with(out, &[(11, "V1")]))];
            }
            vec![
                (Leg::Venue, "H", vec![(11, id.into())]),
                (Leg::Client, "8", with(out, &[(11, "T-0-C1"), (17, "X1")])),
            ]
        }
    };
    let v = scripted(Scenario::NewAck, relay("V1"));
    assert!(v.pass && v.notes.len() == 1, "{v:?}");
    assert!(!scripted(Scenario::NewAck, relay("UNKNOWN")).pass);
}

#[test]
fn a_completing_fill_with_an_open_cancel_can_be_pending_or_filled() {
    let relay = |status: &'static str| {
        move |out: &Out| {
            let venue = format!("V{}", get(&out.fields, 11).unwrap());
            if out.leg == Leg::Client {
                let mut fields = with(out, &[(11, &venue)]);
                if get(&fields, 41).is_some() {
                    set(&mut fields, 41, "VT-0-C1");
                }
                return vec![(Leg::Venue, out.kind, fields)];
            }
            let mut fields = out.fields.clone();
            for tag in [11, 41] {
                if let Some(id) = get(&out.fields, tag) {
                    let id = id.trim_start_matches('V').to_owned();
                    set(&mut fields, tag, &id);
                }
            }
            if get(&fields, 150) == Some("F") {
                assert_eq!(
                    get(&fields, 39),
                    Some("6"),
                    "the venue follows the FIX ranking"
                );
                set(&mut fields, 39, status);
            }
            vec![(Leg::Client, out.kind, fields)]
        }
    };
    for status in ["6", "2"] {
        let v = scripted(Scenario::FullFillWhileCancelPending, relay(status));
        assert!(v.pass, "{status}: {}", v.reason);
    }
    assert!(!scripted(Scenario::FullFillWhileCancelPending, relay("1")).pass);
}

#[test]
fn an_additional_tag_cannot_replace_a_scripted_term() {
    // HandlInst has no scripted meaning, so an OMS can need another value.
    // PossResend belongs to the header, where the profile cannot add a tag.
    let free = [21, 97];
    let options = Options {
        extra: vec![],
        ..options(Version::Fix44, Version::Fix44)
    };
    for scenario in Scenario::ALL {
        for out in simulate(&options, scenario, Fault::None, || 0).1 {
            if out.leg == Leg::Client {
                for (tag, _) in &out.fields {
                    assert!(
                        MANAGED.contains(tag) || free.contains(tag),
                        "{scenario:?} sets {tag}"
                    );
                }
            }
        }
    }
}
