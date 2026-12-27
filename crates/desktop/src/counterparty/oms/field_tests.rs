//! What the OMS does to each field that it relays, and how the test profile decides on it.
use super::profile::{self, Layer, Level, SuiteProfile};
use super::tests::{
    Fault, correlate_wire, get, options, remove, set, simulate_change, simulate_wire,
};
use super::*;
use crate::load::LoadGlobals;

type Change = fn(Leg, &mut Msg, usize);

enum Verdict {
    /// The scenario fails, with this text in its reason.
    Fail(&'static str),
    /// The scenario passes and names the field, by its key in the test profile.
    Note(&'static str),
}
use Verdict::{Fail, Note};

/// One change to the messages that an OMS relays.
struct Case {
    name: &'static str,
    change: Change,
    scenario: Scenario,
    verdict: Verdict,
    /// The rule that Analyze DMA history gives for the same messages.
    history: &'static str,
}

fn venue(leg: Leg, msg: &Msg, kinds: &[&str]) -> bool {
    leg == Leg::Venue && kinds.contains(&msg.kind.as_str())
}

fn client(leg: Leg, msg: &Msg, kinds: &[&str]) -> bool {
    leg == Leg::Client && kinds.contains(&msg.kind.as_str())
}

macro_rules! case {
    ($name:literal, $when:ident $kinds:expr, $edit:expr, $scenario:ident, $verdict:expr, $history:literal) => {
        Case {
            name: $name,
            change: |leg, msg, number| {
                if $when(leg, msg, &$kinds) {
                    let edit: fn(&mut Vec<(u32, String)>, usize) = $edit;
                    edit(&mut msg.fields, number);
                }
            },
            scenario: Scenario::$scenario,
            verdict: $verdict,
            history: $history,
        }
    };
}

#[rustfmt::skip]
fn cases() -> Vec<Case> {
    vec![
        case!("account dropped", venue ["D"], |f, _| remove(f, 1), NewAck, Note("1"), "dma.changed_tag"),
        case!("account wrong", venue ["D"], |f, _| set(f, 1, "WRONG"), NewAck, Note("1"), "dma.changed_tag"),
        case!("route wrong", venue ["D"], |f, _| set(f, 100, "XLON"), NewAck, Note("100"), "dma.changed_tag"),
        case!("custom tag dropped", venue ["D"], |f, _| remove(f, 9001), NewAck, Note("9001"), "dma.changed_tag"),
        case!("Day sent as GTC", venue ["D", "G"], |f, _| set(f, 59, "1"), NewAck, Fail("TimeInForce (59)"), "dma.terms_mismatch"),
        case!("cancel quantity", venue ["F"], |f, _| set(f, 38, "1"), Cancel, Fail("OrderQty (38)"), "dma.terms_mismatch"),
        case!("leg side flipped", venue ["AB"], |f, _| {
            let side = f.iter_mut().rfind(|(tag, _)| *tag == 624).unwrap();
            side.1 = "1".into();
        }, MultilegNewAck, Fail("Leg 2. NewOrderMultileg on the venue leg: LegSide (624)"), "dma.terms_mismatch"),
        case!("leg symbol dropped", venue ["AB"], |f, _| {
            let at = f.iter().position(|(tag, _)| *tag == 623).unwrap();
            f.remove(at);
        }, MultilegNewAck, Fail("Leg 1."), "dma.terms_mismatch"),
        case!("client OrderID changes", client ["8"], |f, n| set(f, 37, &format!("O{n}")), FullFill, Fail("OrderID (37) changed"), "dma.state_mismatch"),
        case!("client price", client ["8"], |f, _| set(f, 44, "1.11"), NewAck, Fail("Price (44)"), "dma.state_mismatch"),
        case!("client order type", client ["8"], |f, _| set(f, 40, "1"), NewAck, Fail("OrdType (40)"), "dma.state_mismatch"),
        case!("cancel reject reason", client ["9"], |f, _| set(f, 102, "3"), CancelReject, Fail("CxlRejReason (102)"), "dma.state_mismatch"),
        case!("reject text dropped", client ["9"], |f, _| remove(f, 58), CancelReject, Note("58"), "dma.changed_tag"),
        case!("order reject text dropped", client ["8"], |f, _| remove(f, 58), VenueReject, Note("58"), "dma.changed_tag"),
        case!("transaction time", client ["8"], |f, _| set(f, 60, "20200101-00:00:00"), NewAck, Note("60"), "dma.changed_tag"),
    ]
}

fn with_custom_tag(client: Version, venue: Version) -> Options {
    let mut options = options(client, venue);
    options.extra.push(TagValue::new(9001, "DESK-7"));
    options
}

#[test]
fn each_changed_field_fails_or_is_named() {
    for case in cases() {
        for (client, venue) in [
            (Version::Fix44, Version::Fix44),
            (Version::Fix43, Version::Fix44),
            (Version::Fix42, Version::Fix44),
        ] {
            if case.scenario.requires_fix43() && client == Version::Fix42 {
                continue;
            }
            let options = with_custom_tag(client, venue);
            let name = format!("{} {client:?}", case.name);
            let (v, _, wire) =
                simulate_change(&options, case.scenario, Fault::None, || 0, case.change);
            match case.verdict {
                Fail(text) => assert!(!v.pass && v.reason.contains(text), "{name}: {v:?}"),
                Note(key) => {
                    assert!(v.pass, "{name}: {}", v.reason);
                    let keys: Vec<_> = v.differences.iter().map(|d| d.key.as_str()).collect();
                    assert_eq!(keys, [key], "{name}");
                    // The profile can make the same change a fault, or accept it.
                    for (rule, pass) in [("(same)", false), ("(any)", true)] {
                        let list = format!("{key}={rule}");
                        let mut strict = options.clone();
                        strict.rules = [0, 1].map(|_| profile::parse_rules(&list).unwrap());
                        let change = case.change;
                        let run =
                            simulate_change(&strict, case.scenario, Fault::None, || 0, change);
                        // Only the words of a reject are free by default, so `(same)` needs a text.
                        assert_eq!(run.0.pass, pass, "{name} {list}: {}", run.0.reason);
                        assert!(run.0.differences.is_empty(), "{name} {list}");
                    }
                }
            }
            let found = correlate_wire(client, venue, wire);
            assert!(
                found.iter().any(|p| p.rule == case.history),
                "{name}: {found:?}"
            );
        }
    }
}

#[test]
fn a_new_order_id_on_a_replace_is_named_and_not_a_fault() {
    let options = options(Version::Fix44, Version::Fix44);
    let change = |leg, msg: &mut Msg, number| {
        if client(leg, msg, &["8"]) && number > 5 {
            set(&mut msg.fields, 37, "AFTER");
        }
    };
    let (v, _, wire) = simulate_change(
        &options,
        Scenario::ReplaceDirect,
        Fault::None,
        || 0,
        |l, m, _| {
            let replaced = get(&m.fields, 150) == Some("5");
            change(l, m, if replaced { 6 } else { 0 });
        },
    );
    assert!(v.pass, "{}", v.reason);
    assert_eq!(v.differences[0].key, "37");
    let found = correlate_wire(Version::Fix44, Version::Fix44, wire);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        (found[0].rule.as_str(), found[0].tag),
        ("dma.changed_tag", Some(37))
    );
}

fn group(suite: serde_json::Value) -> LoadGlobals {
    LoadGlobals {
        label: "UAT".into(),
        symbols: "ACME, IBM".into(),
        customer: "CUST-1,CUST-2".into(),
        account: "ACC-1".into(),
        additional_tags: "100=XNAS".into(),
        suite: Some(serde_json::from_value(suite).unwrap()),
    }
}

fn resolve(
    group: &LoadGlobals,
    scenario: Scenario,
    versions: [Version; 2],
) -> crate::Result<Result<Options, String>> {
    if let Some(suite) = &group.suite {
        suite.validate()?;
    }
    let session = profile::Session {
        client: versions[0],
        venue: versions[1],
        prefix: "T".into(),
        utc_ms: 1_765_000_000_000,
    };
    profile::resolve(group, &Layer::default(), scenario, &session)
}

const FIX44: [Version; 2] = [Version::Fix44; 2];

#[test]
fn a_lower_level_overrides_the_level_above() {
    let group = group(serde_json::json!({
        "all": { "qty": "100", "price": "10.25", "client_tags": "9001=ALL" },
        "groups": { "cancel": { "account": "GROUP", "client_tags": "9001=GROUP" } },
        "scenarios": {
            "cancel_reject": { "account": "ONE", "client_tags": "9001=;F:9002=ONLY-F", "side": "2" }
        }
    }));
    let seen = |scenario, kind: &str| {
        let o = resolve(&group, scenario, FIX44).unwrap().unwrap();
        (o.side, profile::tags_for(&o.extra, Version::Fix44, kind))
    };
    let tags = |list: &[(u32, &str)]| -> Vec<(u32, String)> {
        list.iter().map(|(t, v)| (*t, (*v).to_owned())).collect()
    };
    let all = tags(&[(1, "ACC-1"), (100, "XNAS"), (9001, "ALL")]);
    assert_eq!(seen(Scenario::NewAck, "D"), ("1".into(), all));
    let middle = tags(&[(1, "GROUP"), (100, "XNAS"), (9001, "GROUP")]);
    assert_eq!(seen(Scenario::Cancel, "D"), ("1".into(), middle));
    let one = tags(&[(1, "ONE"), (100, "XNAS")]);
    assert_eq!(seen(Scenario::CancelReject, "D"), ("2".into(), one));
    assert!(
        seen(Scenario::CancelReject, "F")
            .1
            .contains(&(9002, "ONLY-F".into()))
    );
}

#[test]
fn a_profile_that_describes_the_mapping_passes_only_that_mapping() {
    let settings = |venue_expect: &str| {
        group(serde_json::json!({
            "system": { "normal": "55=ACME;48=US0378331005;22=4", "tick": "0.05", "lot": "5" },
            "all": {
                "qty": "100", "price": "10.25", "trader": "TR-1",
                "client_tags": "9001=DESK", "venue_tags": "8:9100=VENUE",
                "venue_expect": venue_expect, "client_expect": "9100=(dropped)",
            },
        }))
    };
    // This OMS maps the account, the symbol and the customer, adds a route, and drops a tag.
    let map = |leg, msg: &mut Msg, _| {
        let f = &mut msg.fields;
        if leg == Leg::Venue && msg.kind != "8" {
            set(f, 1, "STREET");
            set(f, 55, "ACME.O");
            set(f, 9200, "ROUTE");
            remove(f, 9001);
            if let Some(id) = f.iter_mut().find(|(tag, _)| *tag == 448) {
                id.1 = "BLOCK".into();
            }
        } else if leg == Leg::Client {
            remove(f, 9100);
            if get(f, 55).is_some() {
                assert_eq!(
                    get(f, 55),
                    Some("ACME.O"),
                    "The venue reports its own symbol."
                );
                set(f, 55, "ACME");
            }
        }
    };
    let right =
        "account=STREET;55=ACME.O;customer=BLOCK;trader=(same);9001=(dropped);9200=(present)";
    for (rules, reason) in [
        (right.to_owned(), None),
        (right.replace("STREET", "OTHER"), Some("Account (1)")),
        (right.replace("ACME.O", "ACME.N"), Some("Symbol (55)")),
        (
            right.replace("BLOCK", "OTHER"),
            Some("Customer (109 or 448)"),
        ),
        (
            right.replace("9001=(dropped)", "9001=(same)"),
            Some("(9001)"),
        ),
        (
            right.replace("9200=(present)", "9200=(dropped)"),
            Some("(9200)"),
        ),
        (format!("{right};D:9300=(present)"), Some("(9300)")),
    ] {
        let options = resolve(&settings(&rules), Scenario::ReplaceAfterPartial, FIX44);
        let options = options.unwrap().unwrap();
        let scenario = Scenario::ReplaceAfterPartial;
        let (v, sent, _) = simulate_change(&options, scenario, Fault::None, || 0, map);
        assert_eq!(v.pass, reason.is_none(), "{rules}: {}", v.reason);
        assert!(
            v.reason.contains(reason.unwrap_or("relayed once")),
            "{}",
            v.reason
        );
        assert!(v.differences.is_empty(), "{rules}: {:?}", v.differences);
        assert_eq!(get(&sent[0].fields, 453), Some("2"));
    }
}

#[test]
fn a_full_profile_sends_valid_fix_and_a_faithful_relay_passes_in_every_version_pair() {
    for client in super::tests::VERSIONS {
        for venue in super::tests::VERSIONS {
            let trader = if client == Version::Fix42 { "" } else { "TR-1" };
            let group = group(serde_json::json!({
                "system": {
                    "normal": "55=ACME;48=US0378331005;22=4;207=XNAS",
                    "legs": "623=1;600=ACME;624=1\n600=IBM;623=2;624=2",
                },
                "all": {
                    "qty": "200", "price": "10.25", "trader": trader, "side": "5",
                    "venue_expect": "account=(same);customer=(same);100=(same)",
                },
            }));
            for scenario in Scenario::ALL {
                if scenario.requires_fix43() && [client, venue].contains(&Version::Fix42) {
                    continue;
                }
                let options = resolve(&group, scenario, [client, venue]).unwrap().unwrap();
                // Another FIX version can lack a tag, so an OMS cannot relay it there.
                let keep = |leg, msg: &mut Msg, _| {
                    let version = if leg == Leg::Client { client } else { venue };
                    let customer = value_of(&msg.fields, Key::Customer).map(str::to_owned);
                    let trader = value_of(&msg.fields, Key::Trader).map(str::to_owned);
                    if leg == Leg::Venue && client != venue {
                        msg.fields
                            .retain(|(t, _)| !matches!(t, 109 | 447 | 448 | 452 | 453));
                        let (Some(id), kind) = (customer, msg.kind.as_str()) else {
                            return;
                        };
                        if version == Version::Fix42 {
                            msg.fields.push((109, id));
                        } else if kind != "q" {
                            msg.fields.push((453, "1".into()));
                            msg.fields
                                .extend([(448, id), (447, "D".into()), (452, "3".into())]);
                        }
                        if let Some(id) = trader {
                            msg.fields
                                .extend([(448, id), (447, "D".into()), (452, "11".into())]);
                        }
                    }
                };
                let name = format!("{client:?}/{venue:?} {scenario:?}");
                let (v, sent, wire) = simulate_change(&options, scenario, Fault::None, || 0, keep);
                let found = correlate_wire(client, venue, wire);
                assert!(found.is_empty(), "{name}: {found:?}");
                assert!(v.pass, "{name}: {}", v.reason);
                assert!(
                    v.notes.is_empty() && v.differences.is_empty(),
                    "{name}: {v:?}"
                );
                for out in sent {
                    let version = if out.leg == Leg::Client {
                        client
                    } else {
                        venue
                    };
                    super::tests::assert_valid_fix(version, &out, &name);
                }
            }
        }
    }
}

#[test]
fn unsupported_orders_are_skipped_with_their_reason() {
    let group = group(serde_json::json!({
        "system": { "order_types": "1, 2", "tifs": "0,3" },
        "all": { "qty": "100", "price": "10" },
        "groups": { "trade_change": { "skip": "no busts in UAT" } },
        "scenarios": { "trade_bust": { "skip": "(run)" } }
    }));
    let skipped: Vec<_> = Scenario::ALL
        .into_iter()
        .filter_map(|s| Some((s, resolve(&group, s, FIX44).unwrap().err()?)))
        .collect();
    let names: Vec<_> = skipped.iter().map(|(s, _)| *s).collect();
    assert_eq!(
        names,
        [
            Scenario::StopOrder,
            Scenario::StopLimitOrder,
            Scenario::FokFill,
            Scenario::FokKill,
            Scenario::GtcOrder,
            Scenario::GtdOrder,
            Scenario::TradeBustFullFill,
            Scenario::TradeCorrect,
            Scenario::TradeCorrectFullFill,
        ]
    );
    assert!(skipped[0].1.contains("OrdType (40) 3"));
    assert!(skipped[8].1.contains("no busts in UAT"));
}

#[test]
#[allow(clippy::too_many_lines)] // One table.
fn a_wrong_setting_is_refused_before_anything_is_sent() {
    let refused = |suite: serde_json::Value, text: &str| {
        let mut suite = suite;
        for (key, value) in [("qty", "100"), ("price", "10.25")] {
            let all = suite.as_object_mut().unwrap().entry("all");
            let all = all.or_insert_with(|| serde_json::json!({}));
            all.as_object_mut()
                .unwrap()
                .entry(key)
                .or_insert(value.into());
        }
        let shown = suite.to_string();
        let error = resolve(&group(suite), Scenario::MultilegNewAck, FIX44).unwrap_err();
        assert!(error.to_string().contains(text), "{shown}: {error}");
    };
    for (suite, text) in [
        // The state and the ID chain stay under test.
        (
            serde_json::json!({"all": {"client_expect": "14=(any)"}}),
            "always checks",
        ),
        (
            serde_json::json!({"all": {"venue_expect": "11=(any)"}}),
            "always checks",
        ),
        (
            serde_json::json!({"all": {"venue_expect": "1=(sam)"}}),
            "(sam) is unknown",
        ),
        (
            serde_json::json!({"all": {"client_tags": "44=1"}}),
            "Remove tag 44",
        ),
        (
            serde_json::json!({"all": {"venue_tags": "151=0"}}),
            "Remove venue tag 151",
        ),
        (
            serde_json::json!({"all": {"client_tags": "49=ME"}}),
            "Tag 49 is reserved",
        ),
        (
            serde_json::json!({"all": {"client_tags": "453=1"}}),
            "Both set the same parties",
        ),
        (serde_json::json!({"all": {"side": "9"}}), "Side cannot be"),
        (
            serde_json::json!({"all": {"qty": "10"}, "system": {"lot": "5"}}),
            "multiple of 50",
        ),
        (
            serde_json::json!({"all": {"price": "10.03"}, "system": {"tick": "0.05"}}),
            "the tick",
        ),
        (
            serde_json::json!({"system": {"tick": "0.000001"}}),
            "at most 5 decimals",
        ),
        (
            serde_json::json!({"system": {"tick": "0"}}),
            "at most 5 decimals",
        ),
        (
            serde_json::json!({"system": {"legs": "600=A"}}),
            "at least two legs",
        ),
        (
            serde_json::json!({"system": {"legs": "623=1\n600=B"}}),
            "needs its symbol",
        ),
        (
            serde_json::json!({"system": {"normal": "48=X"}}),
            "needs its symbol",
        ),
        (
            serde_json::json!({"all": {"instrument": "option"}}),
            "option instrument",
        ),
        (
            serde_json::json!({"system": {"people_ms": "0"}}),
            "Person's deadline",
        ),
    ] {
        refused(suite, text);
    }
    let unknown = r#"{"label":"U","symbols":"A","suite":{"all":{"quantity":"1"}}}"#;
    assert!(
        LoadGlobals::from_json(unknown)
            .unwrap_err()
            .to_string()
            .contains("quantity")
    );
    let unknown = r#"{"label":"U","symbols":"A","suit":{}}"#;
    assert!(
        LoadGlobals::from_json(unknown)
            .unwrap_err()
            .to_string()
            .contains("suit")
    );
}

#[test]
fn a_request_that_a_person_answers_has_its_own_deadline_and_is_not_a_fault() {
    let mut options = options(Version::Fix44, Version::Fix44);
    options.people_ms = Some(4_000);
    let run_with = |answer_at: Option<u64>| {
        let mut oms = super::tests::Oms::new(Version::Fix44, Version::Fix44, Fault::None);
        let mut run = Run::new(&options, Scenario::CancelDirect, 0);
        let mut held: Vec<(Leg, Msg)> = Vec::new();
        let mut now = 0;
        while !run.done(now) {
            for out in run.poll(now) {
                let relayed = oms.handle(&out);
                if out.kind == "F" {
                    held = relayed;
                } else {
                    for (leg, msg) in relayed {
                        run.received(leg, msg);
                    }
                }
            }
            if answer_at == Some(now) {
                for (leg, msg) in held.drain(..) {
                    run.received(leg, msg);
                }
            }
            now += 1;
        }
        (run.verdict(), now)
    };
    let (late, _) = run_with(Some(3_000));
    assert!(late.pass, "{}", late.reason);
    let (never, now) = run_with(None);
    assert!(!never.pass && never.declined, "{never:?}");
    assert!(
        never.reason.contains("person's deadline"),
        "{}",
        never.reason
    );
    assert!(now >= 4_000 + SETTLE_MS);
}

#[test]
fn a_mass_cancel_that_the_oms_splits_is_not_a_fault_and_one_that_it_ignores_is() {
    let options = options(Version::Fix44, Version::Fix44);
    let run_with = |split: Option<&str>| {
        let mut oms = super::tests::Oms::new(Version::Fix44, Version::Fix44, Fault::None);
        let mut run = Run::new(&options, Scenario::OrderMassCancel, 0);
        let mut now = 0;
        while !run.done(now) {
            for out in run.poll(now) {
                if out.kind != "q" {
                    for (leg, msg) in oms.handle(&out) {
                        run.received(leg, msg);
                    }
                    continue;
                }
                let msg = |kind: &str, fields: &[(u32, &str)]| Msg {
                    kind: kind.into(),
                    fields: fields.iter().map(|(t, v)| (*t, (*v).to_owned())).collect(),
                };
                let asked = get(&out.fields, 11).unwrap();
                run.received(
                    Leg::Client,
                    msg("r", &[(11, asked), (530, "1"), (531, "1")]),
                );
                if let Some(orig) = split {
                    run.received(Leg::Venue, msg("F", &[(11, "OMS-V9"), (41, orig)]));
                }
            }
            now += 1;
        }
        run.verdict()
    };
    let split = run_with(Some("OMS-V1"));
    assert!(
        split.declined && split.reason.contains("each open order itself"),
        "{split:?}"
    );
    let wrong = run_with(Some("OTHER"));
    assert!(!wrong.pass && !wrong.declined, "{wrong:?}");
    let ignored = run_with(None);
    assert!(!ignored.pass && !ignored.declined, "{ignored:?}");
}

#[test]
fn a_mass_cancel_cancels_the_open_order() {
    let options = options(Version::Fix44, Version::Fix44);
    let (v, _, wire) = simulate_wire(&options, Scenario::OrderMassCancel, Fault::None, || 0);
    assert!(v.pass, "{}", v.reason);
    let last = wire
        .iter()
        .rfind(|(_, leg, sent, _)| *leg == Leg::Client && !sent);
    let last = &last.unwrap().3;
    assert_eq!((last.get(39), last.get(11)), (Some("4"), Some("T-0-C1")));
}

#[test]
fn preflight_sends_one_order_with_the_scenario_settings_and_closes_it() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut oms = super::tests::Oms::new(Version::Fix44, Version::Fix44, Fault::None);
    let mut run = Run::preflight(&options, Scenario::MarketOrder, 0);
    let mut sent = Vec::new();
    let mut now = 0;
    while !run.done(now) {
        for out in run.poll(now) {
            for (leg, msg) in oms.handle(&out) {
                run.received(leg, msg);
            }
            sent.push(out);
        }
        now += 1;
    }
    assert!(run.verdict().pass, "{}", run.verdict().reason);
    let requests: Vec<_> = sent.iter().filter(|o| o.leg == Leg::Client).collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(get(&requests[0].fields, 40), Some("1"));
    assert_eq!(get(&sent.last().unwrap().fields, 39), Some("C"));
}

#[test]
fn preflight_shows_why_the_oms_refuses_the_order() {
    let options = options(Version::Fix44, Version::Fix44);
    let mut run = Run::preflight(&options, Scenario::NewAck, 0);
    let order = run.poll(0).remove(0);
    let mut fields = order.fields.clone();
    let refusal = [
        (37, "NONE"),
        (17, "X1"),
        (150, "8"),
        (39, "8"),
        (14, "0"),
        (151, "0"),
        (6, "0"),
    ];
    for (tag, value) in refusal.into_iter().chain([(58, "Unknown account")]) {
        set(&mut fields, tag, value);
    }
    let kind = "8".to_owned();
    run.received(Leg::Client, Msg { kind, fields });
    let mut now = 1;
    while !run.done(now) {
        assert!(run.poll(now).is_empty(), "Nothing follows a refused order.");
        now += 1;
    }
    let verdict = run.verdict();
    assert!(!verdict.pass && verdict.declined, "{verdict:?}");
    assert!(
        verdict.reason.contains("Unknown account"),
        "{}",
        verdict.reason
    );
}

#[test]
fn an_order_id_rule_frees_a_change_only_when_it_allows_any_value() {
    let change = |leg, msg: &mut Msg, number| {
        if client(leg, msg, &["8"]) {
            set(&mut msg.fields, 37, &format!("O{number}"));
        }
    };
    for (rule, pass) in [("(any)", true), ("(present)", false), ("(same)", false)] {
        let mut options = options(Version::Fix44, Version::Fix44);
        options.rules[Leg::Client.index()] = profile::parse_rules(&format!("37={rule}")).unwrap();
        let (v, ..) = simulate_change(&options, Scenario::FullFill, Fault::None, || 0, change);
        assert_eq!(v.pass, pass, "{rule}: {}", v.reason);
    }
}

#[test]
fn venue_reports_carry_the_received_instrument_and_the_tags_for_their_type() {
    let mut options = options(Version::Fix44, Version::Fix44);
    options.instrument = profile::parse_tags("48=OURS;22=4").unwrap();
    options.venue_extra = profile::parse_tags("8:9100=REPORT;9:9200=REJECT;9300=BOTH").unwrap();
    options.rules[Leg::Venue.index()] = profile::parse_rules("48=THEIRS").unwrap();
    let map = |leg, msg: &mut Msg, _| {
        if get(&msg.fields, 48).is_some() {
            let own = if leg == Leg::Venue { "THEIRS" } else { "OURS" };
            set(&mut msg.fields, 48, own);
        }
    };
    let (v, sent, _) = simulate_change(&options, Scenario::CancelReject, Fault::None, || 0, map);
    assert!(v.pass, "{}", v.reason);
    let shown = |kind: &str| {
        let out = sent.iter().find(|o| o.leg == Leg::Venue && o.kind == kind);
        let fields = &out.unwrap().fields;
        [48, 22, 9100, 9200, 9300].map(|tag| get(fields, tag))
    };
    let report = [
        Some("THEIRS"),
        Some("4"),
        Some("REPORT"),
        None,
        Some("BOTH"),
    ];
    assert_eq!(shown("8"), report);
    assert_eq!(shown("9"), [None, None, None, Some("REJECT"), Some("BOTH")]);
}

#[test]
fn an_expected_number_ignores_its_format_and_an_expected_text_does_not() {
    let run = |rules: &str, tag: u32, value: &'static str| {
        let mut options = options(Version::Fix44, Version::Fix44);
        options.rules[Leg::Venue.index()] = profile::parse_rules(rules).unwrap();
        let change = |leg, msg: &mut Msg, _| {
            if venue(leg, msg, &["D"]) {
                set(&mut msg.fields, tag, value);
            }
        };
        simulate_change(&options, Scenario::NewAck, Fault::None, || 0, change).0
    };
    assert!(run("44=10.30", 44, "10.3").pass);
    assert!(!run("44=10.30", 44, "10.4").pass);
    assert!(run("1=0010", 1, "0010").pass);
    assert!(!run("1=0010", 1, "10").pass);
    // An order without legs has nothing that a leg rule could check.
    assert!(run("600=ANY", 1, "ACC").pass);
}

#[test]
fn a_rule_for_a_leg_field_applies_to_each_leg() {
    let map = |leg, msg: &mut Msg, _| {
        if venue(leg, msg, &["AB"]) {
            for (_, value) in msg.fields.iter_mut().filter(|(tag, _)| *tag == 600) {
                "MAPPED".clone_into(value);
            }
        }
    };
    for (value, pass) in [("MAPPED", true), ("OTHER", false)] {
        let mut options = options(Version::Fix44, Version::Fix44);
        let rules = profile::parse_rules(&format!("600={value}")).unwrap();
        options.rules[Leg::Venue.index()] = rules;
        let scenario = Scenario::MultilegNewAck;
        let (v, ..) = simulate_change(&options, scenario, Fault::None, || 0, map);
        assert_eq!(v.pass, pass, "{value}: {}", v.reason);
    }
}

#[test]
fn agreed_tags_follow_the_profile_and_the_version_of_each_leg() {
    let group = group(serde_json::json!({
        "system": { "allowed": "447=N, 5001" },
        "all": { "client_tags": "9001=A;100=X", "venue_expect": "9200=(present)" },
        "scenarios": { "cancel": { "venue_tags": "9100=B" } }
    }));
    let allowed = |version| profile::allowed(&group, &Layer::default(), version);
    assert_eq!(allowed(Version::Fix44), "447=N, 5001, 9001, 9100, 9200");
    assert_eq!(allowed(Version::Fix42), "5001, 9001, 9100, 9200");
}

#[test]
fn every_scenario_group_has_scenarios_and_a_title() {
    for group in ScenarioGroup::ALL {
        assert!(
            Scenario::ALL.iter().any(|s| s.group() == group),
            "{group:?}"
        );
        assert_ne!(group.title(), "");
    }
    let mut suite = SuiteProfile::default();
    suite.layer_mut(Level::Group(ScenarioGroup::Race)).qty = " ".into();
    suite.drop_blank_levels();
    assert_eq!(suite, SuiteProfile::default());
}

#[test]
fn a_form_shows_the_value_that_a_blank_setting_takes() {
    let group = group(serde_json::json!({
        "all": { "qty": "100", "side": "2" },
        "groups": { "cancel": { "qty": "300", "client_tags": "9001=G" } },
        "scenarios": { "cancel": { "qty": "500" } }
    }));
    let at = |level| {
        let layer = group.inherited(level);
        (layer.qty, layer.side, layer.customer, layer.client_tags)
    };
    let shown = |qty: &str, side: &str, tags: &str| {
        (
            qty.to_owned(),
            side.to_owned(),
            "CUST-1,CUST-2".to_owned(),
            tags.to_owned(),
        )
    };
    assert_eq!(at(Level::All), shown("", "1", "100=XNAS"));
    assert_eq!(group.inherited(Level::All).instrument, "normal");
    let cancels = Level::Group(ScenarioGroup::Cancel);
    assert_eq!(at(cancels), shown("100", "2", "100=XNAS"));
    let one = Level::Scenario(Scenario::Cancel);
    assert_eq!(at(one), shown("300", "2", "100=XNAS;9001=G"));
    let suite = group.suite.as_ref().unwrap();
    assert!(suite.has(Level::All) && suite.has(cancels) && suite.has(one));
    assert!(!suite.has(Level::Scenario(Scenario::NewAck)));
}
