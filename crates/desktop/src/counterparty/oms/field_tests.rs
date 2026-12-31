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
        case!("leg currency changed", venue ["AB"], |f, _| {
            let currency = f.iter_mut().rfind(|(tag, _)| *tag == 942).unwrap();
            currency.1 = "EUR".into();
        }, MultilegNewAck, Fail("Leg 2. NewOrderMultileg on the venue leg: LegStrikeCurrency (942)"), "dma.terms_mismatch"),
        case!("identifier dropped", venue ["D"], |f, _| remove(f, 48), NewAck, Note("48"), "dma.changed_tag"),
        case!("identifier wrong", venue ["D"], |f, _| set(f, 48, "WRONG"), NewAck, Fail("SecurityID (48)"), "dma.changed_tag"),
        case!("customer wrong", venue ["D"], |f, _| {
            set_party(f, "3", "WRONG");
            if get(f, 109).is_some() {
                set(f, 109, "WRONG");
            }
        }, NewAck, Note("customer"), "dma.changed_tag"),
        case!("trader wrong", venue ["AB"], |f, _| set_party(f, "11", "WRONG"), MultilegNewAck, Note("trader"), "dma.changed_tag"),
        case!("client OrderID changes", client ["8"], |f, n| set(f, 37, &format!("O{n}")), FullFill, Fail("OrderID (37) changed"), "dma.state_mismatch"),
        case!("client price", client ["8"], |f, _| set(f, 44, "1.11"), NewAck, Fail("Price (44)"), "dma.state_mismatch"),
        case!("client order type", client ["8"], |f, _| set(f, 40, "1"), NewAck, Fail("OrdType (40)"), "dma.state_mismatch"),
        case!("cancel reject reason", client ["9"], |f, _| set(f, 102, "3"), CancelReject, Fail("CxlRejReason (102)"), "dma.state_mismatch"),
        case!("reject text dropped", client ["9"], |f, _| remove(f, 58), CancelReject, Note("58"), "dma.changed_tag"),
        case!("order reject text dropped", client ["8"], |f, _| remove(f, 58), VenueReject, Note("58"), "dma.changed_tag"),
        case!("group field dropped", venue ["D"], |f, _| remove(f, 79), NewAck, Note("79"), "dma.changed_tag"),
        case!("group field wrong", venue ["D"], |f, _| set(f, 79, "WRONG"), NewAck, Note("79"), "dma.changed_tag"),
        case!("transaction time", client ["8"], |f, _| set(f, 60, "20200101-00:00:00"), NewAck, Note("60"), "dma.changed_tag"),
    ]
}

fn with_custom_tag(client: Version, venue: Version) -> Options {
    let mut options = options(client, venue);
    options.extra.push(TagValue::new(9001, "DESK-7"));
    let allocation = profile::parse_tags("D:78=1;D:79=ACC;D:80=100").unwrap();
    options.extra.extend(allocation);
    options.instrument = profile::parse_tags("48=US0378331005;22=4").unwrap();
    options.customer = "CUST".into();
    if client != Version::Fix42 {
        options.trader = "TRADER".into();
    }
    options.legs = ["1", "2"]
        .map(|side| {
            vec![
                (600, "ACME".into()),
                (623, "1".into()),
                (624, side.into()),
                (942, "USD".into()),
            ]
        })
        .to_vec();
    options
}

/// Gives the party with this role another ID.
fn set_party(fields: &mut [(u32, String)], role: &str, id: &str) {
    let mut at = None;
    for index in 0..fields.len() {
        match (fields[index].0, fields[index].1.as_str()) {
            (448, _) => at = Some(index),
            (452, found) if found == role => id.clone_into(&mut fields[at.unwrap()].1),
            _ => {}
        }
    }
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
            if case.name == "customer wrong" {
                assert_eq!(found[0].tag, Some(448), "{name}");
            }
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
        preflight: false,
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
                "venue_expect": venue_expect, "client_expect": "9100=(dropped);55=(same)",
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
    let versions = super::tests::VERSIONS;
    let share = "55=ACME;48=US0378331005;22=4;207=XNAS";
    for pair in versions.iter().flat_map(|c| versions.map(|v| [*c, v])) {
        // FIX 4.3 describes an option only with CFICode.
        let option = if pair[0] == Version::Fix43 {
            "55=ACME;461=OCXXXX;200=202612;541=20261218;202=150"
        } else {
            "55=ACME;167=OPT;200=202612;205=18;541=20261218;201=1;202=150"
        };
        for (instrument, mapped) in [(share, false), (option, false), (share, true)] {
            for scenario in Scenario::ALL {
                if !(scenario.requires_fix43() && pair.contains(&Version::Fix42)) {
                    relay_faithfully(pair, instrument, mapped, scenario);
                }
            }
        }
    }
}

/// Relays one scenario as a correct OMS does. `mapped` gives the venue other values, which the
/// profile expects.
fn relay_faithfully(pair: [Version; 2], instrument: &str, mapped: bool, scenario: Scenario) {
    let [client, venue] = pair;
    let trader = if client == Version::Fix42 { "" } else { "TR-1" };
    let (venue_expect, client_expect) = if mapped {
        ("account=STREET;customer=BLOCK;100=XLON", "account=DESK")
    } else {
        ("account=(same);customer=(same);100=(same)", "")
    };
    let group = group(serde_json::json!({
        "system": {
            "normal": instrument,
            "restricted": "BLOCKED",
            "unknown": "55=BLOCKED;48=NONE;22=4",
            "legs": "623=1;600=ACME;624=1;942=USD\n600=IBM;623=2;624=2",
        },
        "all": {
            "qty": "200", "price": "10.25", "trader": trader, "side": "5",
            "venue_expect": venue_expect, "client_expect": client_expect,
        },
    }));
    let options = resolve(&group, scenario, pair).unwrap().unwrap();
    let relay = |leg, msg: &mut Msg, _| {
        let version = if leg == Leg::Client { client } else { venue };
        convert(version, msg);
        let kind = msg.kind.clone();
        let mut map = |key, tag, value| {
            if mapped && carries(version, &kind, key) {
                set(&mut msg.fields, tag, value);
            }
        };
        if leg == Leg::Client {
            map(Key::Tag(1), 1, "DESK");
            return;
        }
        map(Key::Tag(1), 1, "STREET");
        map(Key::Tag(100), 100, "XLON");
        if version == Version::Fix42 {
            map(Key::Customer, 109, "BLOCK");
        } else if mapped && carries(version, &kind, Key::Customer) {
            if value_of(&msg.fields, Key::Customer).is_none() {
                msg.fields.extend([(448, String::new()), (452, "3".into())]);
            }
            set_party(&mut msg.fields, "3", "BLOCK");
        }
    };
    let name = format!("{client:?}/{venue:?} {scenario:?} {instrument} {mapped}");
    let (v, sent, wire) = simulate_change(&options, scenario, Fault::None, || 0, relay);
    assert!(v.pass, "{name}: {}", v.reason);
    let quiet = v.notes.is_empty() && v.differences.is_empty();
    assert!(quiet, "{name}: {v:?}");
    // Saved history cannot know that the venue or the client was wrong on purpose.
    if !mapped && !scenario.is_faulty() {
        let found = correlate_wire(client, venue, wire);
        assert!(found.is_empty(), "{name}: {found:?}");
    }
    for out in sent {
        let version = if out.leg == Leg::Client {
            client
        } else {
            venue
        };
        if !super::tests::invalid_on_purpose(scenario, &out) {
            super::tests::assert_valid_fix(version, &out, &name);
        }
    }
}

/// Writes each fact in the form of the receiving FIX version.
fn convert(version: Version, msg: &mut Msg) {
    let kind = msg.kind.clone();
    let has = |tag| carries(version, &kind, Key::Tag(tag));
    let read = |key| value_of(&msg.fields, key).map(str::to_owned);
    let (customer, trader) = (read(Key::Customer), read(Key::Trader));
    let date = [541, 205]
        .iter()
        .find_map(|tag| contract_fact(*tag, &[], &msg.fields));
    let call = read(Key::Tag(201)).is_some() || read(Key::Tag(461)).is_some();
    let fields = &mut msg.fields;
    if !has(461) {
        remove(fields, 461);
    }
    fields.retain(|(tag, _)| {
        !matches!(tag, 109 | 447 | 448 | 452 | 453)
            && (!matches!(tag, 201 | 205 | 541) || has(*tag))
    });
    if let Some(date) = date {
        for (tag, value) in [(541, date.as_str()), (205, &date[6..])] {
            if has(tag) {
                set(fields, tag, value);
            }
        }
    }
    if call && version == Version::Fix43 {
        remove(fields, 167);
        set(fields, 461, "OCXXXX");
    } else if call && has(201) {
        set(fields, 167, "OPT");
        set(fields, 201, "1");
    }
    if !carries(version, &kind, Key::Customer) {
        return;
    }
    if version == Version::Fix42 {
        fields.extend(customer.map(|id| (109, id)));
        return;
    }
    let parties = [(customer, "3"), (trader, "11")];
    let parties: Vec<_> = parties
        .into_iter()
        .filter_map(|(id, role)| Some((id?, role)))
        .collect();
    if !parties.is_empty() {
        fields.push((453, parties.len().to_string()));
    }
    for (id, role) in parties {
        fields.extend([(448, id), (447, "D".into()), (452, role.into())]);
    }
}

#[test]
fn a_put_and_a_future_are_read_from_cfi_code() {
    for (normal, right, wrong) in [
        (
            "55=ACME;167=OPT;200=202612;201=0;202=150",
            "OPXXXX",
            "OCXXXX",
        ),
        ("55=ACME;167=FUT;200=202612", "FXXXXX", "OXXXXX"),
    ] {
        let group = group(serde_json::json!({
            "system": { "normal": normal }, "all": { "qty": "100", "price": "10" },
        }));
        let pair = [Version::Fix44, Version::Fix43];
        let options = resolve(&group, Scenario::NewAck, pair).unwrap().unwrap();
        for (code, pass) in [(right, true), (wrong, false)] {
            let relay = |leg, msg: &mut Msg, _| {
                if leg == Leg::Venue {
                    remove(&mut msg.fields, 167);
                    remove(&mut msg.fields, 201);
                    set(&mut msg.fields, 461, code);
                }
            };
            let (v, ..) = simulate_change(&options, Scenario::NewAck, Fault::None, || 0, relay);
            assert_eq!(v.pass, pass, "{normal} {code}: {}", v.reason);
            assert!(v.differences.is_empty(), "{:?}", v.differences);
        }
    }
}

#[test]
fn saved_global_identity_reaches_setup_and_regression_once() {
    let parties = "453=2;448=CLIENT;447=N;452=3;448=TRADER;447=D;452=11";
    for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
        for identity in ["", "109=MANUAL", parties] {
            let mut saved = group(serde_json::json!({}));
            saved.suite = None;
            saved.additional_tags = format!("9001=DESK;{identity}");
            let form = saved.clone().for_suite();

            for scenario in Scenario::ALL {
                resolve(&form, scenario, [version; 2])
                    .unwrap_or_else(|error| panic!("{scenario:?}: {error}"))
                    .ok();
            }
            let options = resolve(&form, Scenario::NewAck, [version; 2])
                .unwrap()
                .unwrap();
            let setup = Run::preflight(&options, Scenario::NewAck, 0).poll(0);
            let run = Run::new(&options, Scenario::NewAck, 0).poll(0);
            assert_eq!(setup, run);
            let fields = &run[0].fields;
            for (tag, value) in [(55, "ACME"), (1, "ACC-1"), (9001, "DESK")] {
                assert_eq!(get(fields, tag), Some(value));
            }
            let actual = fields
                .iter()
                .filter(|(tag, _)| *tag == 109 || profile::party_tag(*tag))
                .map(|(tag, value)| format!("{tag}={value}"))
                .collect::<Vec<_>>()
                .join(";");
            let expected = match (identity, version) {
                ("", Version::Fix42) => "109=CUST-1",
                ("", _) => "453=1;448=CUST-1;447=D;452=3",
                _ => identity,
            };
            assert_eq!(actual, expected);
            assert_eq!(saved.customer, "CUST-1,CUST-2");
        }
    }
}

#[test]
fn explicit_identity_can_be_overridden_or_removed_across_scopes() {
    for (base, over, expected) in [
        ("D:109=OLD", "109=NEW", "NEW"),
        ("D:109=OLD", "109=", "CUST-1"),
        ("453=1;448=OLD;447=D;452=3", "453=", "CUST-1"),
    ] {
        let form = group(serde_json::json!({
            "all": {"client_tags":base},
            "scenarios":{"new_ack":{"client_tags":over}}
        }))
        .for_suite();
        let options = resolve(&form, Scenario::NewAck, FIX44).unwrap().unwrap();
        let order = Run::new(&options, Scenario::NewAck, 0).poll(0);
        assert_eq!(value_of(&order[0].fields, Key::Customer), Some(expected));
    }
}

#[test]
fn fix42_keeps_explicit_parties_on_cancel() {
    let mut form = group(serde_json::json!({})).for_suite();
    form.additional_tags = "453=1;448=DESK;447=D;452=3".into();
    let options = resolve(&form, Scenario::Cancel, [Version::Fix42; 2])
        .unwrap()
        .unwrap();
    let run = Run::new(&options, Scenario::Cancel, 0);
    for kind in ["D", "F", "G"] {
        let mut fields = Vec::new();
        run.append_extra(kind, &mut fields);
        assert_eq!(value_of(&fields, Key::Customer), Some("DESK"), "{kind}");
        assert_eq!(get(&fields, 109), None);
    }
}

#[test]
fn validate_explicit_parties_before_sending() {
    let mut form = group(serde_json::json!({})).for_suite();
    for tags in [
        "448=DESK;447=D;452=3",
        "453=+1;448=DESK;447=D;452=3",
        "453=1;448=DESK;447=D;452=3;802=+1;523=ONE;803=1",
        "D:453=1;448=DESK;447=D;452=3;F:448=OTHER",
        "453=1;448=DESK;447=D;452=3;802=2;523=ONE;803=1",
        "453=1;448=DESK;447=D;452=3;802=1;803=1;523=ONE",
    ] {
        form.additional_tags = tags.into();
        assert!(
            resolve(&form, Scenario::NewAck, FIX44)
                .unwrap_err()
                .to_string()
                .contains("Parties group")
        );
    }
    form.additional_tags = "453=1;448=DESK;447=D;452=3;802=2;523=ONE;803=1;523=TWO;803=2".into();
    let options = resolve(&form, Scenario::NewAck, FIX44).unwrap().unwrap();
    let sent = Run::new(&options, Scenario::NewAck, 0).poll(0);
    assert_eq!(
        sent[0].fields.iter().filter(|(tag, _)| *tag == 523).count(),
        2
    );
    assert!(resolve(&form, Scenario::NewAck, [Version::Fix43; 2]).is_err());
}

#[test]
fn scoped_identity_only_overrides_matching_requests() {
    let mut saved = group(serde_json::json!({})).for_suite();
    saved.additional_tags = "D:109=MANUAL".into();
    let options = resolve(&saved, Scenario::Cancel, FIX44).unwrap().unwrap();
    let run = Run::new(&options, Scenario::Cancel, 0);
    let mut fields = Vec::new();
    run.append_extra("D", &mut fields);
    assert_eq!(value_of(&fields, Key::Customer), Some("MANUAL"));
    assert_eq!(get(&fields, 453), None);
    fields.clear();
    run.append_extra("F", &mut fields);
    assert_eq!(value_of(&fields, Key::Customer), Some("CUST-1"));
}

#[test]
fn a_missing_scenario_instrument_does_not_block_other_orders() {
    let form =
        group(serde_json::json!({"scenarios":{"cancel":{"instrument":"option"}}})).for_suite();
    assert!(
        resolve(&form, Scenario::Cancel, FIX44)
            .unwrap()
            .unwrap_err()
            .contains("option instrument")
    );
    assert!(resolve(&form, Scenario::NewAck, FIX44).unwrap().is_ok());
}

#[test]
fn a_client_tag_can_carry_the_customer() {
    let mut group = group(serde_json::json!({
        "all": { "qty": "100", "price": "10", "client_tags": "109=DESK" },
    }));
    group.customer.clear();
    let options = resolve(&group, Scenario::NewAck, [Version::Fix42; 2])
        .unwrap()
        .unwrap();
    let (v, sent, _) = simulate_wire(&options, Scenario::NewAck, Fault::None, || 0);
    assert!(v.pass, "{}", v.reason);
    assert_eq!(get(&sent[0].fields, 109), Some("DESK"));
}

#[test]
fn an_option_that_another_fix_version_writes_wrong_or_not_at_all_is_found() {
    let run = |pair: [Version; 2], change: Change| {
        let group = group(serde_json::json!({
            "system": { "normal": "55=ACME;167=OPT;200=202612;205=18;541=20261218;201=1;202=150" },
            "all": { "qty": "100", "price": "10" },
        }));
        let options = resolve(&group, Scenario::NewAck, pair).unwrap().unwrap();
        let relay = |leg, msg: &mut Msg, number| {
            convert(if leg == Leg::Client { pair[0] } else { pair[1] }, msg);
            change(leg, msg, number);
        };
        simulate_change(&options, Scenario::NewAck, Fault::None, || 0, relay).0
    };
    let to_44 = [Version::Fix42, Version::Fix44];
    let to_43 = [Version::Fix44, Version::Fix43];
    let wrong_day = run(to_44, |leg, msg, _| {
        if venue(leg, msg, &["D"]) {
            set(&mut msg.fields, 541, "20261225");
        }
    });
    assert!(
        !wrong_day.pass && wrong_day.reason.contains("20261218"),
        "{wrong_day:?}"
    );
    let no_day = run(to_44, |_, msg, _| remove(&mut msg.fields, 541));
    assert!(no_day.pass, "{}", no_day.reason);
    assert_eq!(no_day.differences[0].key, "541");
    let put = run(to_43, |leg, msg, _| {
        if venue(leg, msg, &["D"]) {
            set(&mut msg.fields, 461, "OPXXXX");
        }
    });
    assert!(!put.pass && put.reason.contains("a call"), "{put:?}");
    let future = run(to_43, |leg, msg, _| {
        if venue(leg, msg, &["D"]) {
            set(&mut msg.fields, 461, "FCXXXX");
        }
    });
    assert!(
        !future.pass && future.reason.contains("an option"),
        "{future:?}"
    );
    let no_strike = run(to_44, |leg, msg, _| {
        if leg == Leg::Venue {
            remove(&mut msg.fields, 202);
        }
    });
    assert!(
        !no_strike.pass && no_strike.reason.contains("StrikePrice (202)"),
        "{no_strike:?}"
    );
}

/// Runs one order with this instrument, expected values at the venue, and relay.
fn run_contract(
    pair: [Version; 2],
    normal: &str,
    expect: &str,
    relay: impl Fn(Leg, &mut Msg, usize),
) -> super::Verdict {
    let group = group(serde_json::json!({
        "system": { "normal": normal },
        "all": { "qty": "100", "price": "10", "venue_expect": expect },
    }));
    let options = resolve(&group, Scenario::NewAck, pair).unwrap().unwrap();
    simulate_change(&options, Scenario::NewAck, Fault::None, || 0, relay).0
}

/// Relays the instrument with `at_venue` in place of the fields that state the contract.
fn mapped_to(at_venue: &str) -> impl Fn(Leg, &mut Msg, usize) {
    let fields = profile::parse_tags(at_venue).unwrap();
    move |leg, msg, _| {
        for tag in [167, 200, 201, 205, 461, 541] {
            remove(&mut msg.fields, tag);
        }
        if leg == Leg::Venue {
            for field in &fields {
                set(&mut msg.fields, field.tag, &field.value);
            }
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One table.
fn a_contract_that_the_client_states_in_another_field_is_compared() {
    use Version::{Fix42, Fix43, Fix44};
    let cfi = "55=ACME;461=OCXXXX;200=202612;202=150";
    let date = "55=ACME;461=OCXXXX;541=20261218;202=150";
    let named = "55=ACME;167=OPT;200=202612;205=18;201=1;202=150";
    // The last item is the text of the failure, or the fields that the notes name.
    for (pair, normal, at_venue, result) in [
        ([Fix43, Fix42], cfi, "167=OPT;200=202612;201=1", Ok(vec![])),
        (
            [Fix43, Fix42],
            cfi,
            "167=OPT;200=202612;201=0",
            Err("(201)"),
        ),
        (
            [Fix43, Fix42],
            cfi,
            "167=FUT;200=202612;201=1",
            Err("(167)"),
        ),
        ([Fix43, Fix42], cfi, "167=CS;200=202612;201=1", Err("(167)")),
        ([Fix43, Fix42], cfi, "200=202612;201=1", Ok(vec!["167"])),
        ([Fix43, Fix42], cfi, "167=OPT;200=202612", Ok(vec!["201"])),
        ([Fix43, Fix42], cfi, "200=202612", Ok(vec!["167", "201"])),
        (
            [Fix44, Fix42],
            cfi,
            "167=OPT;200=202612;201=0",
            Err("(201)"),
        ),
        ([Fix44, Fix44], cfi, "200=202612;201=0", Err("(201)")),
        ([Fix44, Fix44], cfi, "200=202612;201=1", Ok(vec!["461"])),
        (
            [Fix44, Fix42],
            date,
            "167=OPT;201=1;200=202612;205=18",
            Ok(vec![]),
        ),
        (
            [Fix44, Fix42],
            date,
            "167=OPT;201=1;200=202612;205=19",
            Err("(205)"),
        ),
        (
            [Fix44, Fix42],
            date,
            "167=OPT;201=1;200=202612",
            Ok(vec!["205"]),
        ),
        (
            [Fix44, Fix42],
            date,
            "167=OPT;201=1;200=202701",
            Err("(200)"),
        ),
        (
            [Fix42, Fix43],
            named,
            "461=OXXXXX;200=202612;541=20261218",
            Ok(vec!["461"]),
        ),
        (
            [Fix42, Fix43],
            named,
            "461=ESXXXX;200=202612;541=20261218",
            Err("(461)"),
        ),
        (
            [Fix43, Fix42],
            "55=ACME;461=FXXXXX",
            "167=FOR",
            Err("(167)"),
        ),
        ([Fix43, Fix42], "55=ACME;461=ESXXXX", "", Ok(vec![])),
        ([Fix43, Fix42], "55=ACME;461=ESXXXX", "167=CS", Ok(vec![])),
        (
            [Fix43, Fix42],
            "55=ACME;461=ESXXXX",
            "167=OPT",
            Err("(167)"),
        ),
    ] {
        let name = format!("{pair:?} {normal} as {at_venue}");
        let v = run_contract(pair, normal, "", mapped_to(at_venue));
        match result {
            Ok(notes) => {
                assert!(v.pass, "{name}: {}", v.reason);
                let keys: Vec<_> = v.differences.iter().map(|d| d.key.as_str()).collect();
                assert_eq!(keys, notes, "{name}");
            }
            Err(text) => assert!(!v.pass && v.reason.contains(text), "{name}: {v:?}"),
        }
    }
}

#[test]
fn an_expected_value_decides_on_the_field_that_the_venue_receives() {
    use Version::{Fix42, Fix43, Fix44};
    let named = "55=ACME;167=OPT;200=202612;205=18;201=1;202=150";
    let date = "55=ACME;167=OPT;200=202612;541=20261218;201=1;202=150";
    let day = "167=OPT;201=1;200=202612;541=20261219";
    let put = "461=OPXXXX;200=202612;541=20261218";
    let next = "167=OPT;201=1;200=202612;205=19";
    let month = "167=OPT;201=1;200=202701;205=18";
    let moved = "167=OPT;201=1;200=202701;541=20270118";
    let month_and_day = "167=OPT;201=1;200=202701;205=19";
    for (pair, normal, at_venue, expect, pass) in [
        ([Fix42, Fix44], named, day, "541=20261219", true),
        ([Fix42, Fix44], named, day, "541=(any)", true),
        ([Fix42, Fix44], named, day, "541=(same)", false),
        ([Fix42, Fix44], named, day, "541=20261218", false),
        ([Fix42, Fix43], named, put, "461=OPXXXX", true),
        ([Fix42, Fix43], named, put, "461=(any)", true),
        ([Fix42, Fix43], named, put, "461=OCXXXX", false),
        ([Fix44, Fix42], date, next, "205=19", true),
        ([Fix44, Fix42], date, next, "205=18", false),
        ([Fix44, Fix42], date, month, "200=202701", true),
        ([Fix44, Fix42], date, month_and_day, "200=202701", false),
        // The rule on 200 does not cover 541.
        ([Fix42, Fix44], named, moved, "200=202701", false),
        // A lost field is a note without a rule. A rule decides on it.
        (
            [Fix42, Fix43],
            named,
            "200=202612;541=20261218",
            "461=(dropped)",
            true,
        ),
        (
            [Fix42, Fix43],
            named,
            "200=202612;541=20261218",
            "461=(same)",
            false,
        ),
        (
            [Fix42, Fix43],
            named,
            "200=202612;541=20261218",
            "461=(present)",
            false,
        ),
        // The rule on the lost field does not cover the one that replaces it.
        (
            [Fix44, Fix44],
            "55=ACME;461=OCXXXX;200=202612",
            "200=202612;201=0",
            "461=(dropped)",
            false,
        ),
    ] {
        let name = format!("{pair:?} {normal} as {at_venue} with {expect}");
        let v = run_contract(pair, normal, expect, mapped_to(at_venue));
        assert_eq!(v.pass, pass, "{name}: {}", v.reason);
        assert!(v.differences.is_empty(), "{name}: {:?}", v.differences);
    }
}

#[test]
fn a_client_report_cannot_change_the_contract_in_another_field() {
    let pair = [Version::Fix44; 2];
    let normal = "55=ACME;461=OCXXXX;200=202612;202=150";
    for (value, pass) in [("1", true), ("0", false)] {
        let v = run_contract(pair, normal, "", |leg, msg, _| {
            if client(leg, msg, &["8"]) {
                set(&mut msg.fields, 201, value);
            }
        });
        assert_eq!(v.pass, pass, "{}", v.reason);
    }
}

#[test]
fn the_venue_reports_the_contract_in_the_fields_that_it_received() {
    let reported = std::cell::RefCell::new(None);
    let map = mapped_to("167=OPT;200=202612;201=1");
    let v = run_contract(
        [Version::Fix43, Version::Fix42],
        "55=ACME;461=OCXXXX;200=202612;202=150",
        "",
        |leg, msg: &mut Msg, number| {
            if client(leg, msg, &["8"]) {
                *reported.borrow_mut() = get(&msg.fields, 201).map(str::to_owned);
            }
            map(leg, msg, number);
        },
    );
    assert!(v.pass, "{}", v.reason);
    assert_eq!(reported.borrow().as_deref(), Some("1"));
}

/// FIX 4.2 has no tag 543, and the profile sends it by naming the message type.
#[test]
fn a_tag_of_another_fix_version_is_compared() {
    for (venue_version, value, notes) in [
        (Version::Fix42, None, 1),
        (Version::Fix42, Some("WRONG"), 1),
        (Version::Fix42, Some("X"), 0),
        (Version::Fix44, None, 1),
    ] {
        let mut options = options(Version::Fix42, venue_version);
        options.extra = profile::parse_tags("D:543=X").unwrap();
        let change = |leg, msg: &mut Msg, _| {
            if venue(leg, msg, &["D"]) {
                remove(&mut msg.fields, 543);
                if let Some(value) = value {
                    set(&mut msg.fields, 543, value);
                }
            }
        };
        let (v, _, wire) = simulate_change(&options, Scenario::NewAck, Fault::None, || 0, change);
        assert!(v.pass, "{}", v.reason);
        assert_eq!(v.differences.len(), notes, "{value:?}: {:?}", v.differences);
        let found = correlate_wire(Version::Fix42, venue_version, wire);
        assert_eq!(found.len(), notes, "{value:?}: {found:?}");
    }
}

#[test]
fn the_history_check_does_not_compare_a_tag_that_the_venue_repeats() {
    let options = with_custom_tag(Version::Fix44, Version::Fix44);
    let split = |leg, msg: &mut Msg, _| {
        if venue(leg, msg, &["D"]) {
            let at = msg.fields.iter().position(|(tag, _)| *tag == 79).unwrap();
            msg.fields.insert(at, (79, "OTHER".into()));
        }
    };
    let (.., wire) = simulate_change(&options, Scenario::NewAck, Fault::None, || 0, split);
    let found = correlate_wire(Version::Fix44, Version::Fix44, wire);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn the_history_check_names_a_changed_customer_once() {
    let mut options = options(Version::Fix44, Version::Fix44);
    options.customer = "CUST".into();
    let change = |leg, msg: &mut Msg, _| {
        if venue(leg, msg, &["D"]) {
            set_party(&mut msg.fields, "3", "WRONG");
        }
    };
    let (.., wire) = simulate_change(&options, Scenario::NewAck, Fault::None, || 0, change);
    let found = correlate_wire(Version::Fix44, Version::Fix44, wire);
    assert_eq!(found.len(), 1, "{found:?}");
    // The party tags must not name the same change again.
    assert_eq!(found[0].hits.len(), 1, "{found:?}");
    assert!(
        format!("{found:?}").contains("Customer is WRONG"),
        "{found:?}"
    );
}

#[test]
fn a_tag_that_the_venue_version_has_no_place_for_can_be_dropped() {
    let mut options = options(Version::Fix44, Version::Fix42);
    options.extra = profile::parse_tags("D:543=X").unwrap();
    let change = |leg, msg: &mut Msg, _| {
        if venue(leg, msg, &["D"]) {
            remove(&mut msg.fields, 543);
        }
    };
    let (v, ..) = simulate_change(&options, Scenario::NewAck, Fault::None, || 0, change);
    assert!(v.pass && v.differences.is_empty(), "{v:?}");
}

#[test]
fn a_group_field_goes_only_where_its_group_goes() {
    let tags = |text: &str, kind: &str| {
        let tags = profile::parse_tags(text).unwrap();
        let sent = profile::tags_for(&tags, Version::Fix44, kind);
        sent.into_iter().map(|(tag, _)| tag).collect::<Vec<_>>()
    };
    assert_eq!(tags("78=1;79=ACC;80=100", "D"), [78, 79, 80]);
    assert_eq!(tags("78=1;79=ACC;80=100", "F"), [0; 0]);
    assert_eq!(tags("79=ACC", "D"), [0; 0]);
    assert_eq!(tags("78=1;79=ACC;78=", "D"), [0; 0]);
    let rules = profile::parse_rules("79=STREET").unwrap();
    let rule = |kind| profile::rule(&rules, Version::Fix44, kind, Key::Tag(79)).is_some();
    assert!(rule("D") && !rule("F"));
}

#[test]
fn a_profile_names_the_instruments_and_the_place_of_a_refusal() {
    let profile = |system: serde_json::Value| {
        let mut value = serde_json::json!({
            "system": {"normal": "ACME"},
            "all": {"qty": "100", "price": "10"},
            "groups": {"client_fault": {"refusal": "venue"}},
            "scenarios": {"zero_quantity": {"refusal": "oms"}},
        });
        let both = value["system"].as_object_mut().unwrap();
        both.extend(system.as_object().unwrap().clone());
        group(value)
    };
    let bare = profile(serde_json::json!({}));
    for (scenario, name) in [
        (Scenario::RestrictedInstrument, "restricted"),
        (Scenario::UnknownInstrument, "unknown"),
    ] {
        let skip = resolve(&bare, scenario, FIX44).unwrap().unwrap_err();
        assert_eq!(skip, format!("The test profile has no {name} instrument."));
    }
    let refuses = |scenario| {
        resolve(&bare, scenario, FIX44)
            .unwrap()
            .unwrap()
            .oms_refuses
    };
    assert_eq!(refuses(Scenario::ZeroQuantity), Some(true));
    assert_eq!(refuses(Scenario::OffLotQuantity), Some(false));
    assert_eq!(refuses(Scenario::Overfill), None);
    let named = profile(serde_json::json!({"restricted": "55=BAN;48=X;22=4", "unknown": "NONE"}));
    let options = resolve(&named, Scenario::RestrictedInstrument, FIX44);
    let options = options.unwrap().unwrap();
    assert_eq!(options.symbol, "ACME");
    let (symbol, tags) = options.faulty_instrument.unwrap();
    assert_eq!((symbol.as_str(), tags.len()), ("BAN", 2));
    // The suite sets these tags itself, also for the faulty order.
    let wrong = profile(serde_json::json!({"restricted": "55=BAN;38=5"}));
    assert!(resolve(&wrong, Scenario::RestrictedInstrument, FIX44).is_err());
}

#[test]
fn unsupported_orders_are_skipped_with_their_reason() {
    let group = group(serde_json::json!({
        "system": {
            "order_types": "1, 2", "tifs": "0,3", "restricted": "BAN", "unknown": "NONE",
        },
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
            "Incomplete Parties group",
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
            serde_json::json!({"system": {"legs": "600=A;612=\n600=B"}}),
            "Enter a value for leg field 612",
        ),
        (
            serde_json::json!({"system": {"legs": "600=A;618=3;619=abc\n600=B"}}),
            "Tag 618",
        ),
        (
            serde_json::json!({"system": {"legs": "600=A\n600=B\u{e9}"}}),
            "ASCII",
        ),
        (serde_json::json!({"all": {"trader": "Ren\u{e9}"}}), "ASCII"),
        (
            serde_json::json!({"all": {"customer": "Ren\u{e9}"}}),
            "ASCII",
        ),
        (
            serde_json::json!({"system": {"normal": "Ren\u{e9}"}}),
            "ASCII",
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
            serde_json::json!({"system": {"normal": "55=ACME;D:453=1"}}),
            "Customer or Client tags",
        ),
        (
            serde_json::json!({"system": {"restricted": "55=TEST;448=DESK"}}),
            "Customer or Client tags",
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
fn agreed_tags_follow_the_selected_scenarios_and_the_version_of_each_leg() {
    use crate::counterparty::agreements::Agreements;
    let form = group(serde_json::json!({
        "all": { "client_tags": "109=ID;9001=A;100=X;541=20261218", "venue_expect": "9200=(present);D:543=X" },
        "scenarios": { "cancel": { "venue_tags": "9100=B" } }
    })).for_suite();
    let profiles =
        [fixreagent::Version::Fix42, fixreagent::Version::Fix44].map(fixreagent::Profile::standard);
    let mut agreed = Agreements::parse("447=N, 5001, D:109", &profiles).unwrap();
    let options = resolve(&form, Scenario::NewAck, [Version::Fix42, Version::Fix44])
        .unwrap()
        .unwrap();
    agreed.infer(profile::extensions(&options), &profiles);
    assert_eq!(agreed.list(), "5001, 9001, 9200, 447=N, D:109");
    let replay = Agreements::parse(&agreed.list(), &profiles).unwrap();
    for p in profiles {
        let applied = agreed.apply(p.clone()).unwrap();
        assert_eq!(applied.digest(), replay.apply(p).unwrap().digest());
        assert_eq!(
            applied
                .field(447)
                .is_some_and(|d| d.values.contains_key("N")),
            applied.version() == fixreagent::Version::Fix44
        );
    }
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

#[test]
fn the_longest_wait_of_a_run_covers_the_deadlines_of_the_profile() {
    let saved = |id, role| crate::store::SavedProfile {
        id,
        profile: crate::model::Profile {
            name: format!("S{id}"),
            version: Version::Fix44,
            role,
            sender: format!("S{id}"),
            target: format!("T{id}"),
            address: "127.0.0.1:9876".parse().unwrap(),
            heartbeat: 30,
            dictionary: None,
        },
    };
    let wait = |suite: serde_json::Value| {
        let config = Config {
            client: 1,
            venue: 2,
            profile: Some(serde_json::json!({ "symbols": "ACME", "suite": suite })),
            ..Config::default()
        };
        let client = saved(1, fix_session::Role::Initiator);
        let venue = saved(2, fix_session::Role::Acceptor);
        let plan = config.plan(&client, &venue, |_| Ok(None)).unwrap();
        plan.longest_wait_ms()
    };
    let all = serde_json::json!({ "qty": "100", "price": "10" });
    assert_eq!(wait(serde_json::json!({ "all": all })), 5_000);
    let one = serde_json::json!({ "all": all, "scenarios": { "cancel": { "reply_ms": "90000" } } });
    assert_eq!(wait(one), 90_000);
    let person = serde_json::json!({ "all": all, "system": { "people_ms": "3600000" } });
    assert_eq!(wait(person), 3_600_000);
}
