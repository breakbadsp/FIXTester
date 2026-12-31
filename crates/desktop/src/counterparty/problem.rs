//! Groups diagnostics and scenario verdicts into problems that a person can act on.
use super::{Case, Row, visible};
use fixreagent::{Check, Dictionary, Flow, Member, Mode, Outcome, Profile, Version};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    MustFix,
    CouldNotCheck,
    Note,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::MustFix => "Must fix",
            Self::CouldNotCheck => "Could not check",
            Self::Note => "Note",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Hash)]
pub enum Area {
    Framing,
    Session,
    Order,
    Message,
    Scenario,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Direction {
    Sent,
    Received,
    Unknown,
}

impl From<Flow> for Direction {
    fn from(flow: Flow) -> Self {
        match flow {
            Flow::Sent => Self::Sent,
            Flow::Received => Self::Received,
            _ => Self::Unknown,
        }
    }
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sent => "We sent",
            Self::Received => "Peer sent",
            Self::Unknown => "Direction unknown",
        }
    }
}

/// The verdict line at the top of the report.
#[derive(Debug, Serialize)]
pub struct Summary {
    /// The worst severity that makes the connection fail or stay unproven.
    pub level: Option<Severity>,
    pub headline: String,
    pub detail: String,
    pub fix_first: bool,
}

pub fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub(super) fn summary(problems: &[Problem], rows: &[Row]) -> Summary {
    let count = |s| problems.iter().filter(|p| p.severity == s).count();
    let (fix, unchecked, notes) = (
        count(Severity::MustFix),
        count(Severity::CouldNotCheck),
        count(Severity::Note),
    );
    let failing: Vec<_> = problems
        .iter()
        .filter(|p| p.severity == Severity::MustFix)
        .collect();
    let affected: std::collections::HashSet<_> = failing
        .iter()
        .flat_map(|p| p.hits.iter().map(|h| h.id))
        .collect();
    let messages = rows.iter().filter(|r| !r.kind.is_empty()).count();
    let by = |d| failing.iter().filter(|p| p.direction == d).count();
    let mut parts = vec![format!(
        "{} of {} affected",
        affected.len(),
        plural(messages, "message")
    )];
    for (n, label) in [
        (by(Direction::Sent), "we sent"),
        (by(Direction::Received), "the peer sent"),
        (by(Direction::Unknown), "direction unknown"),
        (unchecked, "could not be checked"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    }
    if notes > 0 {
        parts.push(plural(notes, "note"));
    }
    let (level, headline) = if fix > 0 {
        (
            Some(Severity::MustFix),
            format!("Not conformant · {} to fix", plural(fix, "problem")),
        )
    } else if unchecked > 0 {
        (
            Some(Severity::CouldNotCheck),
            format!("No failures · {unchecked} could not be checked"),
        )
    } else if notes > 0 {
        (
            Some(Severity::Note),
            "Review notes and agreed exceptions".into(),
        )
    } else {
        (None, "No problems found".into())
    };
    Summary {
        level,
        headline,
        detail: parts.join(" · "),
        fix_first: failing.iter().any(|p| p.fix_first),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub id: u64,
    pub observed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Problem {
    pub severity: Severity,
    /// Later results can depend on this problem.
    pub fix_first: bool,
    pub area: Area,
    pub direction: Direction,
    pub rule: String,
    pub tag: Option<u32>,
    /// MsgType (35) of the messages, for the type filter.
    pub kind: String,
    /// The message type as people read it, such as `Heartbeat (35=0)`.
    pub message: String,
    /// Private mode can show the observed values.
    pub public: bool,
    pub title: String,
    pub what: String,
    pub why: String,
    pub fix: String,
    pub expected: String,
    pub hits: Vec<Hit>,
}

fn severity(o: Outcome) -> Option<Severity> {
    match o {
        Outcome::Fail => Some(Severity::MustFix),
        Outcome::Inconclusive | Outcome::Unsupported | Outcome::TestError => {
            Some(Severity::CouldNotCheck)
        }
        Outcome::Observation => Some(Severity::Note),
        Outcome::Pass | Outcome::Skipped => None,
    }
}

fn area(rule: &str) -> Area {
    match rule.split_once('.').map_or(rule, |(head, _)| head) {
        "frame" | "input" => Area::Framing,
        "field" if matches!(rule, "field.syntax" | "field.truncated") => Area::Framing,
        "data" if rule == "data.length" => Area::Framing,
        "session" | "sequence" | "time" => Area::Session,
        "order" => Area::Order,
        _ => Area::Message,
    }
}

struct Context<'a> {
    p: &'a Profile,
    rows: HashMap<u64, &'a Row>,
}

impl Context<'_> {
    fn direction(&self, id: u64) -> Direction {
        self.rows
            .get(&id)
            .map_or(Direction::Unknown, |r| r.direction)
    }
    fn kind(&self, id: u64) -> &str {
        self.rows.get(&id).map_or_default(|r| r.kind.as_str())
    }
    fn field(&self, tag: Option<u32>) -> String {
        match tag {
            Some(t) => self
                .p
                .field(t)
                .map_or_else(|| format!("tag {t}"), |d| format!("{} ({t})", d.name)),
            None => "a field".into(),
        }
    }
    fn message(&self, kind: &str) -> String {
        match self.p.dictionary().messages.get(kind) {
            Some(m) => format!("{} (35={kind})", m.name),
            None if kind.is_empty() || kind == "?" => "the message".into(),
            None => format!("35={kind}"),
        }
    }
    fn type_label(&self, kind: &str) -> String {
        if kind.is_empty() || kind == "?" {
            "Unknown type".into()
        } else {
            self.message(kind)
        }
    }
}

pub(super) fn problems(
    checks: &[Check],
    cases: &[Case],
    rows: &[Row],
    p: &Profile,
    custom_dictionary: bool,
) -> Vec<Problem> {
    let cx = Context {
        p,
        rows: rows.iter().map(|r| (r.id, r)).collect(),
    };
    let mut groups: BTreeMap<_, Problem> = BTreeMap::new();
    for c in checks {
        let f = &c.finding;
        let (Some(severity), Some(first)) = (severity(f.outcome), c.events.first()) else {
            continue;
        };
        let id = first.0;
        let kind = cx.kind(id).to_owned();
        let direction = cx.direction(id);
        let key = (
            severity,
            &f.rule,
            f.tag,
            kind.clone(),
            direction,
            &f.expected,
        );
        let problem = groups
            .entry(key)
            .or_insert_with(|| from_check(&cx, f, severity, &kind, direction));
        problem.hits.push(Hit {
            id,
            observed: f.observed.clone(),
        });
    }
    let mut out: Vec<Problem> = groups.into_values().collect();
    out.extend(cases.iter().filter_map(|c| scenario(c, &cx)));
    for p in &mut out {
        p.hits.sort_by_key(|h| h.id);
        // First, because one message can carry several bad values.
        // Another FIX version says nothing about a dictionary that replaces the standard one.
        if !custom_dictionary {
            explain_versions(p, &cx);
        }
        p.hits.dedup_by_key(|h| h.id);
    }
    out.sort_by_key(|p| {
        (
            p.severity,
            !p.fix_first,
            std::cmp::Reverse(p.hits.len()),
            p.hits.first().map(|h| h.id),
        )
    });
    out
}

/// The group paths where the standard message of `version` allows the field.
/// An empty path is the top level.
fn places(version: Version, kind: &str, tag: u32) -> BTreeSet<Vec<u32>> {
    fn add(
        d: &Dictionary,
        members: &[Member],
        tag: u32,
        path: &mut Vec<u32>,
        out: &mut BTreeSet<Vec<u32>>,
    ) {
        for member in members {
            match member {
                Member::Component(name, _) => {
                    if let Some(children) = d.components.get(name) {
                        add(d, children, tag, path, out);
                    }
                }
                Member::Field(t, _) | Member::Group(t, _, _) => {
                    if *t == tag {
                        out.insert(path.clone());
                    }
                    if let Member::Group(_, _, children) = member {
                        path.push(*t);
                        add(d, children, tag, path, out);
                        path.pop();
                    }
                }
            }
        }
    }
    let profile = Profile::standard(version);
    let d = profile.dictionary();
    let body = d.messages.get(kind).map_or(&[][..], |m| &m.members);
    let mut out = BTreeSet::new();
    for members in [body, &d.header, &d.trailer] {
        add(d, members, tag, &mut vec![], &mut out);
    }
    out
}

/// "valid in higher versions (FIX.4.3 and FIX.4.4)", or `None` when no other
/// built-in version matches.
fn valid_in(current: Version, matches: impl Fn(&Profile) -> bool) -> Option<String> {
    let (mut higher, mut lower) = (vec![], vec![]);
    for v in Version::ALL.into_iter().filter(|&v| v != current) {
        if matches(&Profile::standard(v)) {
            if v as usize > current as usize {
                higher.push(v.begin_string());
            } else {
                lower.push(v.begin_string());
            }
        }
    }
    let phrase = |list: Vec<&str>, order: &str| match list[..] {
        [] => None,
        [one] => Some(format!("a {order} version ({one})")),
        _ => Some(format!("{order} versions ({})", list.join(" and "))),
    };
    let parts: Vec<_> = [phrase(higher, "higher"), phrase(lower, "lower")]
        .into_iter()
        .flatten()
        .collect();
    (!parts.is_empty()).then(|| format!("valid in {}", parts.join(" and ")))
}

/// One note for each rejected value that another version defines.
fn value_notes(p: &Problem, cx: &Context, tag: u32) -> BTreeSet<String> {
    let version = cx.p.version();
    let values: BTreeSet<_> = p
        .hits
        .iter()
        .flat_map(|h| match cx.p.field(tag) {
            Some(d) if d.kind.starts_with("MULTIPLE") => h.observed.split(' ').collect(),
            _ => vec![h.observed.as_str()],
        })
        .filter(|v| cx.p.field(tag).is_none_or(|d| !d.values.contains_key(*v)))
        .collect();
    values
        .into_iter()
        .filter_map(|value| {
            let label = |o: &Profile| {
                if tag == 35 {
                    o.dictionary().messages.get(value).map(|m| m.name.clone())
                } else {
                    o.field(tag)?.values.get(value).cloned()
                }
            };
            let place = valid_in(version, |o| label(o).is_some())?;
            // Private mode shows this text, so it must not show a private value.
            if !p.public {
                return Some(format!(" A value sent here is {place}."));
            }
            let name = Version::ALL
                .into_iter()
                .rev()
                .find_map(|v| label(&Profile::standard(v)))?;
            Some(format!(" {tag}={value} ({name}) is {place}."))
        })
        .collect()
}

/// Say where a rejected field, value or message type is valid. The finding
/// stays a failure in the selected version.
fn explain_versions(p: &mut Problem, cx: &Context) {
    let version = cx.p.version();
    let begin = version.begin_string();
    let Some(tag) = p.tag else { return };
    // Another version helps only if it allows the field in a place that this one
    // does not, and the message has the groups that lead to that place.
    let here = places(version, &p.kind, tag);
    let sent = |path: &[u32]| {
        p.hits
            .iter()
            .filter_map(|h| cx.rows.get(&h.id))
            .any(|r| path.iter().all(|group| r.tags.contains(group)))
    };
    let allowed = valid_in(version, |o| {
        places(o.version(), &p.kind, tag)
            .difference(&here)
            .any(|path| p.rule == "field.version" || sent(path))
    });
    match p.rule.as_str() {
        "field.version" => {
            let Some(name) = Version::ALL
                .into_iter()
                .rev()
                .find_map(|v| Some(Profile::standard(v).field(tag)?.name.clone()))
            else {
                return;
            };
            p.title = format!("{name} ({tag}) is not part of {begin}");
            let message = &p.message;
            if let Some(place) = allowed {
                p.title = format!("{}, but is {place}", p.title);
                p.what =
                    format!("{begin} does not define {name} ({tag}). It is {place} for {message}.");
                p.fix = "Remove the field, or use a FIX version that defines it if the peer supports that version.".into();
            } else if let Some(place) = valid_in(version, |o| o.field(tag).is_some()) {
                p.what = format!(
                    "{begin} does not define {name} ({tag}). The field is {place}, but not for {message}."
                );
            }
        }
        "field.disallowed" => {
            if let Some(place) = allowed {
                p.title = format!("{}, but is {place}", p.title);
            }
        }
        "field.enum" | "message.type" => {
            let notes = value_notes(p, cx, tag);
            p.what.extend(notes);
        }
        _ => {}
    }
}

fn from_check(
    cx: &Context,
    f: &fixreagent::Finding,
    severity: Severity,
    kind: &str,
    direction: Direction,
) -> Problem {
    let area = area(&f.rule);
    let text = text(&f.rule);
    let fill = |t: &str| {
        t.replace("{field}", &cx.field(f.tag))
            .replace("{message}", &cx.message(kind))
            .replace("{version}", cx.p.version().begin_string())
            .replace("{expected}", &f.expected)
            .replace("{tag}", &f.tag.map_or_default(|t| t.to_string()))
    };
    let mut title = fill(text.title);
    let mut what = fill(text.what);
    let mut fix = fill(text.fix);
    if f.tag == Some(447)
        && let Some(def) = cx.p.field(447)
    {
        match f.rule.as_str() {
            "field.enum" | "field.type" => {
                let codes = def.values.keys().cloned().collect::<Vec<_>>().join(", ");
                let mic = if def.values.contains_key("G") {
                    " or G (MIC)"
                } else {
                    ""
                };
                fix = format!(
                    "Choose one {} code from {codes}. For example, use D (Proprietary){mic} when applicable.",
                    cx.p.version().begin_string()
                );
                if !def.values.contains_key("N") {
                    fix.push_str(" N (Legal Entity Identifier) joined FIX in a later extension pack. If both sides agreed to it, enter 447=N in Allowed tags and values and replay offline.");
                }
            }
            "field.disallowed" if kind == "8" => {
                title = fill("{field} is outside the Parties group in {message}");
                what = "PartyIDSource belongs to a Parties entry. A missing count or an unexpected field can put it outside that entry.".into();
                fix = "Check the count (453) and field order (448, 447, 452). If a custom tag interrupts the entry, add its number to Allowed tags and values and replay.".into();
            }
            "group.order" | "group.delimiter" => {
                fix = "Start each Parties entry with PartyID (448). Send the fields in order (448, 447, 452).".into();
            }
            _ => {}
        }
    }
    Problem {
        severity,
        fix_first: severity == Severity::MustFix && matches!(area, Area::Framing | Area::Session),
        area,
        direction,
        rule: f.rule.clone(),
        tag: f.tag,
        kind: kind.into(),
        message: cx.type_label(kind),
        public: f.tag.is_none_or(visible),
        title,
        what,
        why: fill(text.why),
        fix,
        expected: f.expected.clone(),
        hits: vec![],
    }
}

fn scenario(c: &Case, cx: &Context) -> Option<Problem> {
    let severity = severity(c.outcome)?;
    let s = &c.spec;
    let label = serde_json::to_value(s.scenario)
        .ok()
        .and_then(|v| v.as_str().map(|v| v.replace('_', " ")))
        .unwrap_or_default();
    let mut label = label.chars();
    let label: String = label
        .next()
        .map_or_default(|c| c.to_uppercase().chain(label).collect());
    let evidence: Vec<_> = c
        .evidence
        .iter()
        .filter(|e| e.outcome == c.outcome)
        .collect();
    let hits: Vec<Hit> = evidence
        .iter()
        .flat_map(|e| {
            e.events.iter().map(|id| Hit {
                id: id.0,
                observed: e.reason.clone(),
            })
        })
        .collect();
    let mut reasons: Vec<&str> = evidence.iter().map(|e| e.reason.as_str()).collect();
    reasons.dedup();
    let tag = (s.scenario == fixreagent::Scenario::TestRequest).then_some(112);
    let kind = hits.first().map_or_default(|h| cx.kind(h.id).to_owned());
    Some(Problem {
        severity,
        fix_first: false,
        area: Area::Scenario,
        direction: hits
            .first()
            .map_or(Direction::Unknown, |h| cx.direction(h.id)),
        rule: s.reference.into(),
        tag,
        message: cx.type_label(&kind),
        kind,
        public: true,
        title: format!(
            "{label} scenario {}",
            match severity {
                Severity::MustFix => "failed",
                Severity::CouldNotCheck => "could not be checked",
                Severity::Note => "has a note",
            }
        ),
        what: format!("Given {}. Expected {}.", s.given, s.expect),
        why: if reasons.is_empty() {
            "No message shows the expected behavior.".into()
        } else {
            reasons.join(" · ")
        },
        fix: if s.mode == Mode::Observe {
            format!("Check the messages below against {}.", s.reference)
        } else {
            "Open Active tests and select Prepare test to run this scenario again.".into()
        },
        expected: s.expect.into(),
        hits,
    })
}

struct Text {
    rule: &'static str,
    title: &'static str,
    what: &'static str,
    why: &'static str,
    fix: &'static str,
}

const fn t(
    rule: &'static str,
    title: &'static str,
    what: &'static str,
    why: &'static str,
    fix: &'static str,
) -> Text {
    Text {
        rule,
        title,
        what,
        why,
        fix,
    }
}

static FALLBACK: Text = t(
    "",
    "{field} fails a check in {message}",
    "Expected: {expected}.",
    "The peer can reject or misread the message.",
    "Compare the message with the FIX specification for {version}.",
);

fn text(rule: &str) -> &'static Text {
    TEXTS.iter().find(|t| t.rule == rule).unwrap_or(&FALLBACK)
}

// Placeholders: {field}, {message}, {version}, {expected}, {tag}.
const TEXTS: &[Text] = &[
    t(
        "field.disallowed",
        "{field} is not allowed in {message}",
        "The {version} dictionary does not define this field for this message type.",
        "A strict peer rejects the message with a session Reject (35=3), reason 2.",
        "Remove the field from this message type, or load the venue dictionary that allows it.",
    ),
    t(
        "field.required",
        "{field} is missing in {message}",
        "The {version} dictionary requires this field in this message type.",
        "The peer can reject the message with a session Reject (35=3), reason 1.",
        "Add the field to the template or to the code that builds this message.",
    ),
    t(
        "field.duplicate",
        "{field} occurs more than once in {message}",
        "Outside a repeating group, a field can occur only once.",
        "The peer can reject the message (35=3, reason 13) or read the wrong value.",
        "Send the field once. For a repeating group, send the count field and then each entry in order.",
    ),
    t(
        "field.empty",
        "{field} has no value in {message}",
        "The field is present, but its value is empty.",
        "The peer can reject the message (35=3, reason 4).",
        "Send a value, or leave the field out when it is optional.",
    ),
    t(
        "field.enum",
        "{field} has an undefined value in {message}",
        "The value is not one that {version} defines for this field. Expected: {expected}.",
        "The peer can reject the message (35=3, reason 5) or misread it.",
        "Map the value to a defined FIX value. If both sides agreed to this value, enter {tag}=value in Allowed tags and values and replay offline.",
    ),
    t(
        "field.type",
        "{field} has a value of the wrong type in {message}",
        "The value does not match the field type {expected}.",
        "The peer can reject the message (35=3, reason 6) or fail to parse it.",
        "Format the value as {expected}.",
    ),
    t(
        "field.unknown",
        "Tag {tag} is not a defined FIX field",
        "The built-in FIX dictionaries do not define this tag.",
        "A strict peer rejects the message (35=3, reason 0).",
        "If both sides agreed to this tag, enter its number in Allowed tags and values and replay offline. Otherwise remove the tag.",
    ),
    t(
        "field.version",
        "{field} is not part of {version}",
        "Another FIX version defines this field, but {version} does not.",
        "A strict {version} peer can reject the message.",
        "Remove the field, or agree on it with the peer in a venue dictionary.",
    ),
    t(
        "field.venue",
        "{field} is not in the venue dictionary",
        "The standard dictionary defines this field, but the venue dictionary does not.",
        "The venue can reject the message.",
        "Remove the field, or update the venue dictionary.",
    ),
    t(
        "field.masked",
        "{field} was hidden in the capture, so it was not checked",
        "The source of the capture replaced this value. The analyser could not check it.",
        "A problem in this field can be present and not reported.",
        "Capture the session without masking, then analyse it again.",
    ),
    t(
        "field.syntax",
        "A field in {message} is not in tag=value form",
        "The analyser could not read a field as a tag number, '=', and a value.",
        "The peer cannot parse the message and can disconnect.",
        "Check the message encoder and the field delimiter.",
    ),
    t(
        "field.truncated",
        "The last field in {message} has no terminator",
        "The message ends before the SOH delimiter of its last field.",
        "The peer cannot parse the message. The capture can also be incomplete.",
        "Check the capture first. Then make sure that the sender writes complete messages.",
    ),
    t(
        "data.length",
        "The data in {message} does not match its length field",
        "The length field gives a different number of bytes than the data field has.",
        "The peer reads the wrong bytes and can lose the rest of the message.",
        "Set the length field to the exact number of bytes in the data field.",
    ),
    t(
        "data.pair",
        "{field} is not followed by its data field in {message}",
        "A length field must come directly before its data field. Expected: {expected}.",
        "The peer cannot read the data field.",
        "Send the data field directly after its length field.",
    ),
    t(
        "frame.checksum",
        "CheckSum (10) is wrong in {message}",
        "The CheckSum does not match the bytes of the message. Expected: {expected}.",
        "The peer discards the message. This can cause sequence gaps and resends.",
        "Calculate CheckSum as the sum of all bytes before tag 10, modulo 256, in three digits.",
    ),
    t(
        "frame.length",
        "BodyLength (9) is wrong in {message}",
        "BodyLength does not match the number of bytes between tag 9 and tag 10. Expected: {expected}.",
        "The peer discards the message or reads it incorrectly.",
        "Calculate BodyLength after all fields are encoded.",
    ),
    t(
        "frame.position",
        "{field} is in the wrong position in {message}",
        "Tags 8, 9 and 35 must be the first three fields, and tag 10 the last. Expected: {expected}.",
        "The peer cannot parse the message.",
        "Write the header fields first and CheckSum last.",
    ),
    t(
        "frame.section",
        "{field} is in the wrong part of {message}",
        "The field belongs in a different part of the message: header, body or trailer.",
        "The peer can reject the message (35=3, reason 14).",
        "Move the field to its correct part of the message.",
    ),
    t(
        "frame.version",
        "BeginString (8) does not match {version}",
        "The message uses a different FIX version from the session. Expected: {expected}.",
        "The peer can reject the message or disconnect.",
        "Use the same FIX version on both sides, or select the correct version for the analysis.",
    ),
    t(
        "group.count",
        "{field} does not match the number of group entries in {message}",
        "The repeating group count is different from the number of entries. Expected: {expected}.",
        "The peer can reject the message (35=3, reason 16) or lose entries.",
        "Set the count field to the number of entries that you send.",
    ),
    t(
        "group.delimiter",
        "A repeating group entry in {message} does not start with its first field",
        "Each group entry must start with the same first field. Expected: tag {expected}.",
        "The peer cannot separate the entries.",
        "Start each group entry with its first field.",
    ),
    t(
        "group.order",
        "Fields of a repeating group in {message} are out of order",
        "The fields in a group entry must be in dictionary order.",
        "The peer can reject the message (35=3, reason 15) or read the wrong entry.",
        "Send the group fields in dictionary order.",
    ),
    t(
        "input.delimiter",
        "The log has no field delimiter",
        "The analyser could not find the character that separates fields.",
        "No message in the log can be checked.",
        "Use SOH or '|' as the field delimiter, then import the log again.",
    ),
    t(
        "message.type",
        "MsgType (35) has an undefined value",
        "The {version} dictionary does not define this message type.",
        "The peer rejects the message (35=3, reason 11) or sends a Business Message Reject (35=j).",
        "Use a defined message type, or load the venue dictionary that defines it.",
    ),
    t(
        "order.price",
        "{field} is missing in {message} for this OrdType (40)",
        "This order type needs this field. Expected: {expected}.",
        "The peer rejects the order.",
        "Send the price fields that the order type needs, for example Price (44) for a limit order.",
    ),
    t(
        "time.original",
        "OrigSendingTime (122) is later than SendingTime (52) in {message}",
        "In a resent message, OrigSendingTime must not be later than SendingTime.",
        "The peer can reject the message (35=3, reason 10).",
        "When you resend, put the original SendingTime in tag 122.",
    ),
    t(
        "time.deviation",
        "SendingTime (52) is too far from the capture time in {message}",
        "SendingTime differs from the capture time by more than the limit. Expected: {expected}.",
        "The peer can reject the message (35=3, reason 10) or log out.",
        "Synchronise the clock (NTP), and send SendingTime in UTC.",
    ),
    t(
        "session.identity",
        "CompID changed during the session",
        "SenderCompID (49) or TargetCompID (56) is different from the values at logon.",
        "The peer rejects the message (35=3, reason 9) and can log out.",
        "Keep the same CompIDs for the full session.",
    ),
    t(
        "session.logon",
        "Logon exchange is not as expected",
        "The Logon (35=A) exchange is not as expected. Expected: {expected}.",
        "The session can fail to start, or start with incorrect settings.",
        "Check the Logon fields, the heartbeat interval (108) and the reply from the peer.",
    ),
    t(
        "session.logout",
        "Logout exchange is not as expected",
        "The Logout (35=5) exchange is not as expected. Expected: {expected}.",
        "The session can end without a clean logout. Sequence numbers can be out of step at the next logon.",
        "Answer each Logout with a Logout before you disconnect.",
    ),
    t(
        "session.reject",
        "Session Reject (35=3) does not match the rejected message",
        "The analyser could not confirm the message or the reason in the Reject. Expected: {expected}.",
        "The reason for the reject can be wrong or unclear.",
        "Check RefSeqNum (45), RefMsgType (372) and SessionRejectReason (373) in the Reject.",
    ),
    t(
        "session.test_request",
        "TestRequest (35=1) has no matching Heartbeat",
        "A TestRequest needs a Heartbeat (35=0) with the same TestReqID (112) before the deadline. Expected: {expected}.",
        "The sender of the TestRequest can think that the session is dead and disconnect.",
        "Answer each TestRequest with a Heartbeat that copies tag 112.",
    ),
    t(
        "session.write",
        "A send is not confirmed in the capture",
        "The capture has a send attempt but no completed write.",
        "The message possibly did not reach the peer.",
        "Check the connection at that time, then capture again.",
    ),
    t(
        "sequence.gap",
        "Messages are missing: MsgSeqNum (34) skipped numbers",
        "The sequence number is higher than expected. Expected: {expected}.",
        "Messages in the gap are lost unless a resend recovers them.",
        "Send a ResendRequest (35=2) for the gap, or check the message store of the sender.",
    ),
    t(
        "sequence.repeat",
        "MsgSeqNum (34) is lower than expected",
        "A message has a sequence number that was already used. Expected: {expected}.",
        "Without PossDupFlag (43=Y), this is a serious error, and the peer logs out.",
        "Set PossDupFlag on resent messages, and reset sequence numbers only by agreement.",
    ),
    t(
        "sequence.recovery",
        "Sequence recovery did not complete",
        "After a gap, the sequence did not return to a continuous state.",
        "Messages can still be missing.",
        "Check the ResendRequest (35=2) and the SequenceReset (35=4) gap fill replies.",
    ),
    t(
        "sequence.resend",
        "ResendRequest (35=2) range is not as expected",
        "The resend range or its answer is not as expected. Expected: {expected}.",
        "Missing messages are possibly not recovered.",
        "Send BeginSeqNo (7) not higher than EndSeqNo (16), and answer the full range.",
    ),
    t(
        "sequence.reset",
        "SequenceReset (35=4) has an invalid NewSeqNo (36)",
        "NewSeqNo must be higher than the current sequence number.",
        "The peer rejects the reset, and the sequence numbers stay out of step.",
        "Set NewSeqNo to the next sequence number to use.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rule_text_is_complete_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for t in TEXTS {
            assert!(seen.insert(t.rule), "{} twice", t.rule);
            for s in [t.title, t.what, t.why, t.fix] {
                assert!(!s.is_empty(), "{}", t.rule);
                let names = s.split('{').skip(1).filter_map(|p| p.split_once('}'));
                for (name, _) in names {
                    assert!(
                        ["field", "message", "version", "expected", "tag"].contains(&name),
                        "{}: {{{name}}}",
                        t.rule
                    );
                }
            }
        }
        assert_eq!(text("no.such.rule").title, FALLBACK.title);
    }
}
