//! The saved settings of one system under test. A value is entered once and applies to each
//! scenario, unless a scenario group or a single scenario has its own value.
use super::{Leg, Options, SCALE, Scenario, ScenarioGroup};
use crate::load::{LoadGlobals, globals::first};
use crate::model::execution::parse_qty;
use crate::{Result, invalid};
use fix_codec::{GroupDef, Member};
use fix_dict::Version;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The reply deadline when a profile sets none.
const REPLY_MS: u64 = 5_000;
const MS_MAX: u64 = 3_600_000;
/// The ID chain and the order state. An expected value for these would switch off the checks
/// that find a lost, repeated or altered execution.
const STATE: [u32; 11] = [11, 14, 17, 19, 20, 31, 32, 39, 41, 150, 151];
/// Tags that the suite sets on venue reports.
const VENUE_MANAGED: [u32; 28] = [
    6, 11, 14, 17, 19, 20, 31, 32, 37, 38, 39, 40, 41, 44, 54, 55, 60, 99, 102, 150, 151, 372, 379,
    380, 434, 530, 531, 555,
];

/// One field of the profile form. Desktop and web draw their forms from these tables.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Input {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// The allowed values. Empty for free text.
    pub choices: &'static [(&'static str, &'static str)],
}

macro_rules! inputs {
    ($(#[$meta:meta])* $name:ident { $($field:ident $label:literal $hint:literal $choices:expr;)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name {
            $(#[serde(skip_serializing_if = "String::is_empty")] pub $field: String,)*
        }

        impl $name {
            pub const INPUTS: &'static [Input] = &[$(Input {
                key: stringify!($field),
                label: $label,
                hint: $hint,
                choices: $choices,
            },)*];

            /// Each value in the order of [`Self::INPUTS`].
            pub fn values_mut(&mut self) -> Vec<&mut String> {
                vec![$(&mut self.$field,)*]
            }

            pub fn values(&self) -> Vec<&String> {
                vec![$(&self.$field,)*]
            }
        }
    };
}

inputs! {
    /// What the system under test trades and how it behaves.
    System {
        normal "Instrument" "AAPL or 55=AAPL;48=US0378331005;22=4" &[];
        option "Option" "55=AAPL;167=OPT;200=202612;201=1;202=150" &[];
        legs "Multileg legs, one per line" "600=AAPL;608=OC;610=202612;612=150;623=1;624=1" &[];
        restricted "Restricted instrument" "A symbol that the OMS must refuse" &[];
        unknown "Unknown instrument" "A symbol that the OMS does not have" &[];
        tick "Tick" "0.01" &[];
        lot "Lot" "1" &[];
        order_types "Order types (40)" "Blank = all, or 1,2" &[];
        tifs "TimeInForce (59)" "Blank = all, or 0,3" &[];
        people_ms "Person's deadline (ms)" "Set it if a person answers cancels and replaces" &[];
        restart_command "Restart command" "A command on this computer that restarts the OMS" &[];
        allowed "Allowed tags and values" "9001, 447=N" &[];
    }
}

inputs! {
    /// The settings of one level. A blank value comes from the level above.
    Layer {
        instrument "Trade" "" &[
            ("normal", "Instrument"), ("option", "Option"),
            ("restricted", "Restricted"), ("unknown", "Unknown"),
        ];
        side "Side" "" &[
            ("1", "Buy"), ("2", "Sell"), ("5", "Sell short"), ("6", "Sell short exempt"),
        ];
        qty "Quantity" "100" &[];
        price "Limit price" "100.25" &[];
        reply_ms "Deadline (ms)" "5000" &[];
        account "Account" "Tag 1" &[];
        customer "Customer" "Tag 109, or Parties from FIX 4.3" &[];
        trader "Trader" "Parties role 11 from FIX 4.3" &[];
        client_tags "Client tags" "100=XNAS;D,G:9001=DESK" &[];
        venue_tags "Venue tags" "8:9100=X1" &[];
        venue_expect "Expected at venue" "1=ACC01;9001=(same)" &[];
        client_expect "Expected at client" "58=(same);60=(any)" &[];
        refusal "Who refuses a faulty request" "Blank = as the scenario needs" &[
            ("oms", "The OMS"), ("venue", "The OMS or the venue"),
        ];
        skip "Reason to skip" "(run) runs it again at a lower level" &[];
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SuiteProfile {
    pub system: System,
    /// The settings of every scenario.
    pub all: Layer,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<ScenarioGroup, Layer>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub scenarios: BTreeMap<Scenario, Layer>,
}

/// The level that a form edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Level {
    #[default]
    All,
    Group(ScenarioGroup),
    Scenario(Scenario),
}

impl SuiteProfile {
    pub fn layer_mut(&mut self, level: Level) -> &mut Layer {
        match level {
            Level::All => &mut self.all,
            Level::Group(group) => self.groups.entry(group).or_default(),
            Level::Scenario(scenario) => self.scenarios.entry(scenario).or_default(),
        }
    }

    /// The level has its own settings.
    pub fn has(&self, level: Level) -> bool {
        match level {
            Level::All => !self.all.is_blank(),
            Level::Group(group) => self.groups.get(&group).is_some_and(|l| !l.is_blank()),
            Level::Scenario(scenario) => {
                let layer = self.scenarios.get(&scenario);
                layer.is_some_and(|l| !l.is_blank())
            }
        }
    }

    pub(crate) fn drop_blank_levels(&mut self) {
        self.groups.retain(|_, layer| !layer.is_blank());
        self.scenarios.retain(|_, layer| !layer.is_blank());
    }

    /// Checks everything that does not depend on the FIX versions of the two legs.
    pub(crate) fn validate(&self) -> Result<()> {
        let system = &self.system;
        for text in [
            &system.normal,
            &system.option,
            &system.restricted,
            &system.unknown,
        ] {
            if !text.trim().is_empty() {
                instrument(text)?;
            }
        }
        legs(&system.legs)?;
        system.sizes()?;
        system.people_ms()?;
        for layer in std::iter::once(&self.all)
            .chain(self.groups.values())
            .chain(self.scenarios.values())
        {
            parse_tags(&layer.client_tags)?;
            parse_tags(&layer.venue_tags)?;
            parse_rules(&layer.venue_expect)?;
            parse_rules(&layer.client_expect)?;
            for (input, value) in Layer::INPUTS.iter().zip(layer.values()) {
                let value = value.trim();
                if !value.is_empty()
                    && !input.choices.is_empty()
                    && !input.choices.iter().any(|(code, _)| *code == value)
                {
                    return Err(invalid(format!("{} cannot be {value:?}.", input.label)));
                }
            }
            for (label, text) in [("Quantity", &layer.qty), ("Deadline", &layer.reply_ms)] {
                if !text.trim().is_empty() {
                    whole(label, text)?;
                }
            }
        }
        Ok(())
    }
}

impl LoadGlobals {
    /// The command that restarts the OMS, or a blank text.
    pub(crate) fn restart_command(&self) -> &str {
        let suite = self.suite.as_ref();
        suite.map_or("", |suite| suite.system.restart_command.trim())
    }

    /// What a blank value at `level` becomes.
    pub fn inherited(&self, level: Level) -> Layer {
        let mut layer = Layer {
            instrument: "normal".into(),
            side: "1".into(),
            reply_ms: REPLY_MS.to_string(),
            account: self.account.clone(),
            customer: self.customer.clone(),
            client_tags: self.additional_tags.clone(),
            ..Layer::default()
        };
        let Some(suite) = self.suite.as_ref().filter(|_| level != Level::All) else {
            return layer;
        };
        layer.merge(&suite.all);
        if let Level::Scenario(scenario) = level
            && let Some(group) = suite.groups.get(&scenario.group())
        {
            layer.merge(group);
        }
        layer
    }
}

impl System {
    /// The symbol of the normal instrument, if it has one.
    pub(crate) fn symbol(&self) -> Option<String> {
        instrument(&self.normal).ok().map(|(symbol, _)| symbol)
    }

    /// The tick in millionths, and the lot.
    fn sizes(&self) -> Result<(u128, u64)> {
        let tick = match self.tick.trim() {
            "" => SCALE / 100,
            // Expected AvgPx values mix two prices in tenths, so a tick needs one spare decimal.
            text => parse_qty(text)
                .filter(|t| *t > 0 && t.is_multiple_of(10))
                .ok_or_else(|| invalid("Enter a tick above 0 with at most 5 decimals."))?,
        };
        let lot = match self.lot.trim() {
            "" => 1,
            text => whole("Lot", text)?,
        };
        Ok((tick, lot))
    }

    fn people_ms(&self) -> Result<Option<u64>> {
        match self.people_ms.trim() {
            "" => Ok(None),
            text => deadline("Person's deadline", text).map(Some),
        }
    }

    /// Why the system under test cannot take this scenario's order.
    fn unsupported(&self, scenario: Scenario) -> Option<String> {
        let spec = scenario.spec();
        [
            ("OrdType (40)", &self.order_types, spec.ord_type),
            ("TimeInForce (59)", &self.tifs, spec.tif),
        ]
        .into_iter()
        .find(|(_, list, code)| {
            !list.trim().is_empty() && !list.split(',').any(|item| item.trim() == *code)
        })
        .map(|(name, _, code)| format!("The test profile does not list {name} {code}."))
    }
}

impl Layer {
    fn is_blank(&self) -> bool {
        self.values().iter().all(|value| value.trim().is_empty())
    }

    /// Puts `lower` on top. Tag lists join, and the last entry for a tag wins.
    fn merge(&mut self, lower: &Self) {
        const LISTS: [&str; 4] = ["client_tags", "venue_tags", "venue_expect", "client_expect"];
        let inputs = Self::INPUTS.iter();
        for ((input, value), next) in inputs.zip(self.values_mut()).zip(lower.values()) {
            if next.trim().is_empty() {
                continue;
            }
            if LISTS.contains(&input.key) && !value.is_empty() {
                value.push(';');
                value.push_str(next);
            } else {
                next.trim().clone_into(value);
            }
        }
    }
}

/// One `Tag=Value` to send, for all message types or only for some.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagValue {
    kinds: Vec<String>,
    pub tag: u32,
    pub value: String,
}

impl TagValue {
    pub fn new(tag: u32, value: &str) -> Self {
        Self {
            kinds: Vec::new(),
            tag,
            value: value.into(),
        }
    }
}

/// The value that a rule looks at. A customer or trader is a tag in one FIX version and a party
/// in the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Tag(u32),
    Customer,
    Trader,
}

/// What the other side must receive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    Same,
    Present,
    Dropped,
    Any,
    Value(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    kinds: Vec<String>,
    pub key: Key,
    /// `None` returns to the built-in check.
    want: Option<Want>,
}

/// The last rule for `key`. A rule without message types covers only the messages that can carry
/// the field, so `100=XLON` does not ask for a route on a cancel.
pub(super) fn rule<'r>(
    rules: &'r [Rule],
    version: Version,
    kind: &str,
    key: Key,
) -> Option<&'r Want> {
    rules
        .iter()
        .rfind(|rule| {
            rule.key == key
                && applies(&rule.kinds, kind)
                && (!rule.kinds.is_empty() || carries(version, kind, key))
        })
        .and_then(|rule| rule.want.as_ref())
}

/// No FIX version defines the tag. A tag of a later version is not custom in an earlier one.
fn custom(tag: u32) -> bool {
    let versions = [Version::Fix42, Version::Fix43, Version::Fix44];
    versions
        .iter()
        .all(|version| version.dictionary().field(tag).is_none())
}

/// The FIX version has a place for the field in this message type. Any message can carry a
/// custom tag.
pub(crate) fn carries(version: Version, kind: &str, key: Key) -> bool {
    let body = version
        .dictionary()
        .message(kind)
        .map(|message| message.body);
    let has = |tag: u32| body.is_some_and(|body| body.contains(tag));
    let grouped = |tag| body.is_some_and(|body| body.groups.iter().any(|g| in_group(g, tag)));
    let parties = body.is_some_and(|body| body.group(453).is_some());
    match key {
        Key::Tag(tag) => custom(tag) || has(tag) || grouped(tag),
        Key::Customer => has(109) || parties,
        Key::Trader => parties,
    }
}

/// The FIX version can also write this value in the field. FIX 4.3 has no SecurityType `OPT`.
pub(crate) fn writable(version: Version, kind: &str, tag: u32, value: &str) -> bool {
    let field = version.dictionary().field(tag);
    carries(version, kind, Key::Tag(tag)) && field.is_none_or(|field| field.accepts_value(value))
}

/// The FIX version has a place for this value of the field in this message type.
pub(crate) fn states(version: Version, kind: &str, key: Key, value: &str) -> bool {
    match key {
        Key::Tag(tag) => writable(version, kind, tag, value),
        Key::Customer | Key::Trader => carries(version, kind, key),
    }
}

/// The tag is the group's count tag or a member, also in a nested group.
pub(crate) fn in_group(group: &GroupDef<'_>, tag: u32) -> bool {
    group.count_tag == tag
        || group.members.iter().any(|member| match member {
            Member::Field(field) => *field == tag,
            Member::Group(group) => in_group(group, tag),
        })
}

/// The field belongs to one leg of a multileg order, and not to a group inside the leg.
pub(crate) fn leg_field(version: Version, kind: &str, tag: u32) -> bool {
    let message = version.dictionary().message(kind);
    message
        .and_then(|message| message.body.group(555))
        .is_some_and(|group| {
            let mut members = group.members.iter();
            members.any(|member| matches!(member, Member::Field(field) if *field == tag))
        })
}

pub(super) fn applies(kinds: &[String], kind: &str) -> bool {
    kinds.is_empty() || kinds.iter().any(|k| k == kind)
}

/// The tags to add to one message. Tags for all message types go only where the FIX version
/// defines them. A group field also needs the group's count tag in the list.
pub(super) fn tags_for(tags: &[TagValue], version: Version, kind: &str) -> Vec<(u32, String)> {
    let body = version
        .dictionary()
        .message(kind)
        .map(|message| message.body);
    let listed = |count: u32| {
        let last = tags
            .iter()
            .rfind(|entry| entry.tag == count && applies(&entry.kinds, kind));
        last.is_some_and(|entry| !entry.value.is_empty())
    };
    let placed = |tag: u32| {
        custom(tag)
            || body.is_some_and(|body| {
                let mut groups = body.groups.iter();
                body.contains(tag) || groups.any(|g| listed(g.count_tag) && in_group(g, tag))
            })
    };
    let mut out: Vec<(u32, String)> = Vec::new();
    for entry in tags.iter().filter(|entry| applies(&entry.kinds, kind)) {
        if entry.kinds.is_empty() && !placed(entry.tag) {
            continue;
        }
        out.retain(|(tag, _)| *tag != entry.tag);
        if !entry.value.is_empty() {
            out.push((entry.tag, entry.value.clone()));
        }
    }
    out
}

pub(super) fn party_tag(tag: u32) -> bool {
    matches!(tag, 453 | 448 | 447 | 452 | 523 | 802 | 803)
}

/// Identity follows the last applicable override, including an empty removal.
/// A count and its members travel together even on venues using nonstandard tags.
pub(super) fn client_tags(tags: &[TagValue], version: Version, kind: &str) -> Vec<(u32, String)> {
    let mut fields = tags_for(tags, version, kind);
    fields.retain(|(tag, _)| *tag != 109 && !party_tag(*tag));
    let identity = carries(version, kind, Key::Customer);
    let applicable = |t: &&TagValue| applies(&t.kinds, kind) && (identity || !t.kinds.is_empty());
    if let Some(id) = tags.iter().filter(applicable).rfind(|t| t.tag == 109)
        && !id.value.is_empty()
    {
        fields.push((109, id.value.clone()));
    }
    fields.extend(
        parties(tags, kind, identity)
            .into_iter()
            .map(|t| (t.tag, t.value.clone())),
    );
    fields
}

fn parties<'a>(tags: &'a [TagValue], kind: &str, identity: bool) -> Vec<&'a TagValue> {
    let mut block = Vec::new();
    let mut selected = false;
    for entry in tags.iter().filter(|t| party_tag(t.tag)) {
        if entry.tag == 453 {
            selected = applies(&entry.kinds, kind) && (identity || !entry.kinds.is_empty());
            if selected {
                block.clear();
            }
        }
        if selected && applies(&entry.kinds, kind) && !entry.value.is_empty() {
            block.push(entry);
        }
    }
    block
}

fn group_count(value: &str, actual: usize) -> bool {
    actual > 0 && value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<usize>() == Ok(actual)
}

fn valid_parties(mut fields: &[&TagValue], version: Version) -> bool {
    let Some((count, body)) = fields.split_first() else {
        return true;
    };
    if count.tag != 453 {
        return false;
    }
    fields = body;
    let mut entries = 0;
    while let [id, source, role, rest @ ..] = fields {
        if (id.tag, source.tag, role.tag) != (448, 447, 452) {
            return false;
        }
        entries += 1;
        fields = rest;
        if let [sub, tail @ ..] = fields {
            match (version, sub.tag) {
                (Version::Fix43, 523) => fields = tail,
                (Version::Fix44, 802) => {
                    fields = tail;
                    let mut subs = 0;
                    while let [value, ty, remaining @ ..] = fields {
                        if (value.tag, ty.tag) != (523, 803) {
                            break;
                        }
                        subs += 1;
                        fields = remaining;
                    }
                    if !group_count(&sub.value, subs) {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }
    fields.is_empty() && group_count(&count.value, entries)
}

fn check_parties(tags: &[TagValue], version: Version) -> Result<()> {
    let mut count = None;
    for entry in tags.iter().filter(|entry| party_tag(entry.tag)) {
        if entry.tag == 453 {
            count = Some(entry);
        } else if count.is_none_or(|c| entry.kinds.iter().any(|kind| !applies(&c.kinds, kind))) {
            return Err(invalid(
                "Start the Parties group with a matching count (453), before PartyID (448).",
            ));
        }
    }
    if count.is_none() {
        return Ok(());
    }
    for kind in ["D", "G", "F", "H", "q", "AB", "AC"] {
        let block = parties(tags, kind, carries(version, kind, Key::Customer));
        if !valid_parties(&block, version) {
            return Err(invalid(format!(
                "Incomplete Parties group on {kind}. Check 453 and each 448, 447, 452 entry. In FIX 4.4, 802 must count 523, 803 pairs."
            )));
        }
    }
    Ok(())
}

/// Splits `D,G:9001=X;1=Y` into message types, name and value.
fn entries(text: &str) -> Result<Vec<(Vec<String>, &str, &str)>> {
    text.split([';', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (name, value) = entry
                .split_once('=')
                .ok_or_else(|| invalid("Write each additional tag as Tag=Value."))?;
            let (kinds, name) = name.split_once(':').unwrap_or(("", name));
            let kinds: Vec<_> = kinds
                .split(',')
                .map(|kind| kind.trim().to_owned())
                .filter(|kind| !kind.is_empty())
                .collect();
            Ok((kinds, name.trim(), value.trim()))
        })
        .collect()
}

fn number(name: &str) -> Result<u32> {
    name.parse::<u32>()
        .map_err(|_| invalid(format!("Enter a numeric additional tag, not {name:?}.")))
}

pub(super) fn parse_tags(text: &str) -> Result<Vec<TagValue>> {
    entries(text)?
        .into_iter()
        .map(|(kinds, name, value)| {
            Ok(TagValue {
                kinds,
                tag: number(name)?,
                value: value.to_owned(),
            })
        })
        .collect()
}

pub(super) fn parse_rules(text: &str) -> Result<Vec<Rule>> {
    entries(text)?
        .into_iter()
        .map(|(kinds, name, value)| {
            let key = match name.to_ascii_lowercase().as_str() {
                "account" => Key::Tag(1),
                "customer" | "109" | "448" => Key::Customer,
                "trader" => Key::Trader,
                name => Key::Tag(number(name)?),
            };
            if let Key::Tag(tag) = key
                && STATE.contains(&tag)
            {
                return Err(invalid(format!(
                    "Tag {tag} has no expected value. The suite always checks the order state and the IDs.",
                )));
            }
            let want = match value {
                "" => None,
                "(same)" => Some(Want::Same),
                "(present)" => Some(Want::Present),
                "(dropped)" => Some(Want::Dropped),
                "(any)" => Some(Want::Any),
                value if value.starts_with('(') => {
                    return Err(invalid(format!(
                        "{value} is unknown. Use (same), (present), (dropped), (any) or a value."
                    )));
                }
                value => Some(Want::Value(value.to_owned())),
            };
            Ok(Rule { kinds, key, want })
        })
        .collect()
}

/// Reads `AAPL` or `55=AAPL;48=...` as the symbol and the other instrument tags.
fn instrument(text: &str) -> Result<(String, Vec<TagValue>)> {
    if !text.contains('=') {
        return Ok((text.trim().to_owned(), Vec::new()));
    }
    let mut tags = parse_tags(text)?;
    if tags
        .iter()
        .any(|entry| party_tag(entry.tag) || entry.tag == 109)
    {
        return Err(invalid(
            "Enter client identity in Customer or Client tags, outside the instrument.",
        ));
    }
    let at = tags
        .iter()
        .position(|entry| entry.tag == 55)
        .ok_or_else(|| invalid("An instrument needs its symbol, for example 55=AAPL."))?;
    Ok((tags.remove(at).value, tags))
}

/// Reads one leg per line, in the field order of the FIX group.
fn legs(text: &str) -> Result<Vec<Vec<(u32, String)>>> {
    let group = Version::Fix44
        .dictionary()
        .message("AB")
        .and_then(|message| message.body.group(555))
        .ok_or_else(|| invalid("The multileg order definition is missing."))?;
    let place = |tag: u32| {
        group
            .members
            .iter()
            .position(|member| matches!(member, Member::Field(field) if *field == tag))
    };
    let mut out = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut leg = Vec::new();
        for entry in parse_tags(line)? {
            let at = place(entry.tag)
                .ok_or_else(|| invalid(format!("Tag {} is not a leg field.", entry.tag)))?;
            if entry.value.is_empty() {
                return Err(invalid(format!(
                    "Enter a value for leg field {}.",
                    entry.tag
                )));
            }
            leg.push((at, (entry.tag, entry.value)));
        }
        leg.sort_by_key(|(at, _)| *at);
        let leg: Vec<_> = leg.into_iter().map(|(_, field)| field).collect();
        if leg.first().is_none_or(|(tag, _)| *tag != 600) {
            return Err(invalid("Each leg needs its symbol, for example 600=AAPL."));
        }
        out.push(leg);
    }
    if out.len() == 1 {
        return Err(invalid("Enter at least two legs, one per line."));
    }
    Ok(out)
}

fn whole(label: &str, text: &str) -> Result<u64> {
    text.trim()
        .parse()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid(format!("Enter a whole number above 0 for {label}.")))
}

fn deadline(label: &str, text: &str) -> Result<u64> {
    whole(label, text)?
        .le(&MS_MAX)
        .then_some(whole(label, text)?)
        .ok_or_else(|| invalid(format!("{label} is above {MS_MAX} ms.")))
}

/// What does not change between the scenarios of one run.
#[derive(Debug, Clone)]
pub(super) struct Session {
    pub client: Version,
    pub venue: Version,
    pub prefix: String,
    pub utc_ms: u64,
}

/// The options of one scenario, or why the profile skips it.
#[allow(clippy::too_many_lines)] // One pass from the profile to the options.
pub(super) fn resolve(
    group: &LoadGlobals,
    direct: &Layer,
    scenario: Scenario,
    session: &Session,
) -> Result<std::result::Result<Options, String>> {
    let blank = SuiteProfile::default();
    let suite = group.suite.as_ref().unwrap_or(&blank);
    let mut layer = group.inherited(Level::All);
    layer.merge(&suite.all);
    layer.merge(direct);
    for lower in [
        suite.groups.get(&scenario.group()),
        suite.scenarios.get(&scenario),
    ]
    .into_iter()
    .flatten()
    {
        layer.merge(lower);
    }
    if !layer.skip.is_empty() && layer.skip != "(run)" {
        return Ok(Err(format!("The test profile skips it: {}", layer.skip)));
    }
    let system = &suite.system;
    if let Some(reason) = system.unsupported(scenario) {
        return Ok(Err(reason));
    }
    let faulty = match scenario {
        Scenario::RestrictedInstrument => Some(("restricted", &system.restricted)),
        Scenario::UnknownInstrument => Some(("unknown", &system.unknown)),
        _ => None,
    };
    let faulty_instrument = match faulty {
        Some((name, text)) if text.trim().is_empty() => {
            return Ok(Err(format!("The test profile has no {name} instrument.")));
        }
        Some((_, text)) => Some(instrument(text)?),
        None => None,
    };
    let chosen = match layer.instrument.as_str() {
        "option" => &system.option,
        "restricted" => &system.restricted,
        "unknown" => &system.unknown,
        _ if system.normal.trim().is_empty() => first(&group.symbols),
        _ => &system.normal,
    };
    if chosen.trim().is_empty()
        && layer.instrument != "normal"
        && layer.instrument != suite.all.instrument
    {
        return Ok(Err(format!(
            "The test profile has no {} instrument.",
            layer.instrument
        )));
    }
    if chosen.trim().is_empty() {
        return Err(invalid(format!(
            "Enter a symbol for the {} instrument.",
            layer.instrument
        )));
    }
    let (symbol, instrument) = instrument(chosen)?;
    let mut extra = Vec::new();
    if !layer.account.is_empty() {
        extra.push(TagValue::new(1, &layer.account));
    }
    extra.extend(parse_tags(&layer.client_tags)?);
    let (tick, lot) = system.sizes()?;
    let qty = layer.qty.trim();
    let options = Options {
        symbol,
        instrument,
        legs: legs(&system.legs)?
            .into_iter()
            .map(|mut leg| {
                leg.retain(|(tag, _)| leg_field(session.client, "AB", *tag));
                leg
            })
            .collect(),
        side: layer.side,
        qty: if qty.is_empty() {
            0
        } else {
            whole("Quantity", qty)?
        },
        price: layer.price,
        tick,
        lot,
        // Load tests rotate through a list of customers.
        customer: first(&layer.customer).to_owned(),
        trader: layer.trader,
        extra,
        venue_extra: parse_tags(&layer.venue_tags)?,
        faulty_instrument,
        oms_refuses: match layer.refusal.as_str() {
            "oms" => Some(true),
            "venue" => Some(false),
            _ => None,
        },
        rules: [
            parse_rules(&layer.client_expect)?,
            parse_rules(&layer.venue_expect)?,
        ],
        reply_ms: deadline("Deadline", &layer.reply_ms)?,
        people_ms: system.people_ms()?,
        client: session.client,
        venue: session.venue,
        prefix: session.prefix.clone(),
        utc_ms: session.utc_ms,
    };
    options.check()?;
    Ok(Ok(options))
}

/// Refuses tags that the suite or the session engine sets.
pub(super) fn check_tags(options: &Options) -> Result<()> {
    let faulty = options.faulty_instrument.iter();
    let sent = options.instrument.iter().chain(&options.extra);
    let sent = sent.chain(faulty.clone().flat_map(|(_, tags)| tags));
    for entry in sent {
        // A blank value removes the tag, so it cannot replace a term.
        if super::MANAGED.contains(&entry.tag) && !entry.value.is_empty() {
            return Err(invalid(format!(
                "Remove tag {}. The suite sets it on each request.",
                entry.tag
            )));
        }
        sendable(options.client, entry)?;
    }
    let values = [
        (55, &options.symbol),
        (109, &options.customer),
        (109, &options.trader),
    ];
    let values = values.into_iter().map(|(tag, value)| (tag, value.as_str()));
    let values = values.chain(faulty.map(|(symbol, _)| (55, symbol.as_str())));
    let legs = options.legs.iter().flatten();
    for (tag, value) in values.chain(legs.map(|(tag, value)| (*tag, value.as_str()))) {
        sendable(options.client, &TagValue::new(tag, value))?;
    }
    for entry in &options.venue_extra {
        if VENUE_MANAGED.contains(&entry.tag) {
            return Err(invalid(format!(
                "Remove venue tag {}. The suite sets it on each report.",
                entry.tag
            )));
        }
        sendable(options.venue, entry)?;
    }
    check_parties(&options.extra, options.client)?;
    if options.client == Version::Fix42 && !options.trader.is_empty() {
        return Err(invalid(
            "FIX 4.2 has no order field for a trader. Clear Trader and use a client tag.",
        ));
    }
    Ok(())
}

/// Uses the send path's own rule, so a run never stops at a tag that it cannot send.
fn sendable(version: Version, entry: &TagValue) -> Result<()> {
    if entry.value.is_empty() {
        return Ok(());
    }
    crate::model::Application::new(version, "D", vec![(entry.tag, entry.value.clone())]).map(drop)
}

/// The agreed tags and values for one leg: the profile's list, and each custom tag that the
/// profile sends or expects.
pub(super) fn allowed(group: &LoadGlobals, direct: &Layer, version: Version) -> String {
    let dict = version.dictionary();
    let mut items = BTreeSet::new();
    let blank = SuiteProfile::default();
    let suite = group.suite.as_ref().unwrap_or(&blank);
    for item in suite.system.allowed.split(',').map(str::trim) {
        let tag = item.split('=').next().unwrap_or_default().trim();
        // The two legs can use different versions. An item that only the other one needs is fine.
        let known = tag.parse().is_ok_and(|tag| dict.field(tag).is_some());
        if !item.is_empty() && (tag.parse::<u32>().is_err() || known == item.contains('=')) {
            items.insert(item.to_owned());
        }
    }
    let layers = [&suite.all, direct].into_iter();
    let layers = layers.chain(suite.groups.values().chain(suite.scenarios.values()));
    let mut lists = vec![group.additional_tags.as_str()];
    let mut expected = Vec::new();
    for layer in layers {
        lists.extend([layer.client_tags.as_str(), layer.venue_tags.as_str()]);
        expected.extend([layer.venue_expect.as_str(), layer.client_expect.as_str()]);
    }
    lists.extend([
        suite.system.normal.as_str(),
        suite.system.option.as_str(),
        suite.system.restricted.as_str(),
        suite.system.unknown.as_str(),
    ]);
    let sent = lists
        .iter()
        .filter_map(|text| parse_tags(text).ok())
        .flatten()
        // New orders also carry explicit client identity tags outside their native FIX version.
        .map(|entry| {
            (
                entry.tag,
                entry.kinds.is_empty() && entry.tag != 109 && !party_tag(entry.tag),
            )
        });
    let wanted = expected
        .iter()
        .filter_map(|text| parse_rules(text).ok())
        .flatten()
        .filter_map(|rule| match rule.key {
            Key::Tag(tag) => Some((tag, rule.kinds.is_empty())),
            Key::Customer | Key::Trader => None,
        });
    for (tag, every_type) in sent.chain(wanted) {
        if dict.field(tag).is_none() && (custom(tag) || !every_type) {
            items.insert(tag.to_string());
        }
    }
    items.into_iter().collect::<Vec<_>>().join(", ")
}

pub(super) fn rules_of(options: &Options, leg: Leg) -> &[Rule] {
    &options.rules[leg.index()]
}
