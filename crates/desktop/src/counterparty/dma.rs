//! Two-leg DMA correlation for saved Workstation history.
//! The recordings hold no OMS state, so every pairing here is inferred: exact IDs first,
//! then order terms and arrival order. An OMS may reject or answer a request on its own,
//! so only a request with neither a forward nor an answer is a drop.
use super::oms::{Key, Msg, carries, in_group, leg_field, legs, same_time, value_of, writable};
use super::problem::{Area, Direction, Hit, Problem, Severity};
use crate::dialect::recorded_dialect;
use crate::model::execution::parse_qty;
use fix_dict::Version;
use fixreagent::{EventKind, Flow, Recording};
use std::collections::{BTreeMap, HashMap, HashSet};

const REQUEST_KINDS: [&str; 7] = ["D", "F", "G", "H", "q", "AB", "AC"];
/// Order terms that must be the same on both legs.
const TERMS: [u32; 9] = [55, 54, 40, 59, 432, 555, 38, 44, 99];
const REPLY_KINDS: [&str; 5] = ["8", "9", "r", "j", "3"];

#[derive(Debug, Clone)]
struct Frame {
    id: u64,
    time_ms: i64,
    sent: bool,
    msg: Msg,
}

impl Frame {
    fn kind(&self) -> &str {
        &self.msg.kind
    }
    fn get(&self, tag: u32) -> &str {
        self.msg.get(tag).unwrap_or_default()
    }
    fn same(&self, other: &Self, tag: u32) -> bool {
        self.msg.get(tag) == other.msg.get(tag)
    }
    fn same_number(&self, other: &Self, tag: u32) -> bool {
        qty_equal(self.msg.get(tag), other.msg.get(tag))
    }
    fn shown(&self, tag: u32) -> String {
        format!("{tag}={}", self.msg.get(tag).unwrap_or("missing"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExecMeaning {
    New,
    Trade,
    Bust,
    Correct,
    Status,
    Canceled,
    Replaced,
    PendingCancel,
    Stopped,
    Rejected,
    Suspended,
    PendingNew,
    Calculated,
    Expired,
    Restated,
    PendingReplace,
    DoneForDay,
    Other(String),
}

impl ExecMeaning {
    fn is_local_pending(&self) -> bool {
        matches!(
            self,
            Self::PendingNew | Self::PendingCancel | Self::PendingReplace
        )
    }
}

#[derive(Debug, Clone)]
struct Issue {
    severity: Severity,
    direction: Direction,
    rule: &'static str,
    tag: u32,
    kind: String,
    id: u64,
    /// Can hold private values. The screen hides it in Private mode.
    observed: String,
}

/// One order across both legs.
#[derive(Debug, Default)]
struct Order {
    /// Client ClOrdID to venue ClOrdID, and back.
    to_venue: HashMap<String, String>,
    to_client: HashMap<String, String>,
    /// The last OrderID (37) that the client saw.
    client_order_id: Option<String>,
    /// Venue ExecID to client ExecID.
    execs: HashMap<String, String>,
    relayed: Vec<(ExecMeaning, String, String)>,
}

/// What the correlator must know about a pair of recordings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope {
    pub client: Version,
    pub venue: Version,
    /// The UTC time in ms at which a storage limit cut both legs.
    pub cut: Option<i64>,
}

/// After a cut, the other half of a message can be missing for this long.
const CUT_MARGIN_MS: i64 = 60_000;

/// Correlate client and venue recordings across an OMS and return DMA relay problems.
pub(super) fn correlate(
    client_rec: &Recording,
    venue_rec: &Recording,
    scope: Scope,
) -> Vec<Problem> {
    let client = extract(client_rec, scope.client);
    let venue = extract(venue_rec, scope.venue);
    let pick = |frames: &[Frame], sent: bool, kinds: &[&str]| -> Vec<Frame> {
        frames
            .iter()
            .filter(|f| f.sent == sent && kinds.contains(&f.kind()))
            .cloned()
            .collect()
    };
    let client_reqs = pick(&client, true, &REQUEST_KINDS);
    // A session Reject belongs to its own leg. It answers a request but is never relayed.
    let venue_reps = pick(&venue, true, &REPLY_KINDS[..4]);
    let mut state = State {
        client_ver: scope.client,
        venue_ver: scope.venue,
        cut: scope.cut,
        // A venue never receives order replies, so any that arrive stay unmatched.
        venue_reqs: pick(
            &venue,
            false,
            &[&REQUEST_KINDS[..], &["8", "9", "r"]].concat(),
        ),
        client_reps: pick(&client, false, &REPLY_KINDS),
        ..State::default()
    };
    state.used_reqs = vec![false; state.venue_reqs.len()];
    state.used_reps = vec![false; state.client_reps.len()];
    state.match_new_orders(&client_reqs);
    for c in &client_reqs {
        match c.kind() {
            "q" => state.match_mass_cancel(c),
            "H" => state.match_status_request(c),
            "F" | "G" | "AC" => state.match_change(c),
            _ => {}
        }
    }
    state.report_unmatched_requests();
    state.match_replies(&venue_reps);
    state.report_unmatched_replies();
    group_issues(state.issues)
}

fn extract(rec: &Recording, version: Version) -> Vec<Frame> {
    let dialect = recorded_dialect(&rec.header).unwrap_or_else(|| version.into());
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for event in &rec.events {
        let EventKind::Message(m) = &event.kind else {
            continue;
        };
        let sent = match m.flow {
            Flow::Sent => true,
            Flow::Received => false,
            _ => continue,
        };
        let Some(msg) = Msg::parse(dialect, &m.bytes) else {
            continue;
        };
        let frame = Frame {
            id: event.id.0,
            time_ms: m
                .utc_ms
                .unwrap_or_else(|| i64::try_from(event.elapsed_ms).unwrap_or(i64::MAX)),
            sent,
            msg,
        };
        // A session resend repeats an earlier message. It is not a second order or report.
        let key = [34, 35, 11, 17].map(|tag| frame.get(tag).to_owned());
        if !seen.insert((sent, frame.kind().to_owned(), key)) && frame.get(43) == "Y" {
            continue;
        }
        out.push(frame);
    }
    out
}

fn exec_meaning(msg: &Msg, version: Version) -> ExecMeaning {
    let exec_type = msg.get(150).unwrap_or_default();
    if version == Version::Fix42 {
        match msg.get(20) {
            Some("1") => return ExecMeaning::Bust,
            Some("2") => return ExecMeaning::Correct,
            Some("3") => return ExecMeaning::Status,
            _ if matches!(exec_type, "1" | "2") => return ExecMeaning::Trade,
            _ => {}
        }
    }
    match exec_type {
        "0" => ExecMeaning::New,
        "1" | "2" | "F" => ExecMeaning::Trade,
        "3" => ExecMeaning::DoneForDay,
        "4" => ExecMeaning::Canceled,
        "5" => ExecMeaning::Replaced,
        "6" => ExecMeaning::PendingCancel,
        "7" => ExecMeaning::Stopped,
        "8" => ExecMeaning::Rejected,
        "9" => ExecMeaning::Suspended,
        "A" => ExecMeaning::PendingNew,
        "B" => ExecMeaning::Calculated,
        "C" => ExecMeaning::Expired,
        "D" => ExecMeaning::Restated,
        "E" => ExecMeaning::PendingReplace,
        "G" => ExecMeaning::Correct,
        "H" => ExecMeaning::Bust,
        "I" => ExecMeaning::Status,
        other => ExecMeaning::Other(other.to_owned()),
    }
}

fn status_matches(
    venue_status: &str,
    venue_ver: Version,
    client_status: &str,
    client_ver: Version,
    meaning: &ExecMeaning,
) -> bool {
    if venue_status == client_status {
        return true;
    }
    // FIX ranks a pending request above Filled, but some systems report Filled.
    if *meaning == ExecMeaning::Trade
        && [(venue_status, client_status), (client_status, venue_status)]
            .iter()
            .any(|&(a, b)| a == "2" && matches!(b, "6" | "E"))
    {
        return true;
    }
    if *meaning == ExecMeaning::Replaced {
        // FIX 4.2/4.3 uses OrdStatus=5 on replace; FIX 4.4 uses the live status (0/1/2).
        if venue_ver != Version::Fix44 && client_ver == Version::Fix44 && venue_status == "5" {
            return matches!(client_status, "0" | "1" | "2");
        }
        if venue_ver == Version::Fix44 && client_ver != Version::Fix44 && client_status == "5" {
            return matches!(venue_status, "0" | "1" | "2");
        }
    }
    false
}

fn qty_equal(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x == y || parse_qty(x).is_some() && parse_qty(x) == parse_qty(y),
        (None, None) => true,
        _ => false,
    }
}

struct State {
    client_ver: Version,
    venue_ver: Version,
    venue_reqs: Vec<Frame>,
    client_reps: Vec<Frame>,
    used_reqs: Vec<bool>,
    used_reps: Vec<bool>,
    orders: Vec<Order>,
    by_client: HashMap<String, usize>,
    by_venue: HashMap<String, usize>,
    /// Venue ClOrdID to client ClOrdID for each mass cancel.
    mass_cancels: HashMap<String, String>,
    /// Mass cancels that the OMS answered itself. It can then cancel each order at the venue.
    split_cancels: Vec<Frame>,
    /// Status requests that the OMS sent for its own use. Their answers stop at the OMS.
    own_queries: Vec<Frame>,
    /// The saved window was cut at this time.
    cut: Option<i64>,
    venue_ids: HashSet<String>,
    issues: Vec<Issue>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            client_ver: Version::Fix44,
            venue_ver: Version::Fix44,
            venue_reqs: Vec::new(),
            client_reps: Vec::new(),
            used_reqs: Vec::new(),
            used_reps: Vec::new(),
            orders: Vec::new(),
            by_client: HashMap::new(),
            by_venue: HashMap::new(),
            mass_cancels: HashMap::new(),
            split_cancels: Vec::new(),
            own_queries: Vec::new(),
            cut: None,
            venue_ids: HashSet::new(),
            issues: Vec::new(),
        }
    }
}

impl State {
    fn issue(
        &mut self,
        direction: Direction,
        rule: &'static str,
        tag: u32,
        at: &Frame,
        observed: String,
    ) {
        // The other half of a received message can lie before the cut.
        let unmatched = matches!(
            rule,
            "dma.unsolicited_venue_request" | "dma.extra_client_report"
        );
        let at_cut = self
            .cut
            .is_some_and(|cut| at.time_ms <= cut.saturating_add(CUT_MARGIN_MS));
        self.issues.push(Issue {
            severity: if unmatched && at_cut {
                Severity::CouldNotCheck
            } else {
                Severity::MustFix
            },
            direction,
            rule,
            tag,
            kind: at.kind().to_owned(),
            id: at.id,
            observed,
        });
    }

    fn differs(&mut self, rule: &'static str, tag: u32, at: &Frame, expected: &str) {
        let observed = format!("{}, expected {tag}={expected}", at.shown(tag));
        self.issue(Direction::Received, rule, tag, at, observed);
    }

    /// The first unused venue request that follows `c`, has its type, and passes `test`.
    fn find_request(&self, c: &Frame, test: impl Fn(&Frame) -> bool) -> Option<usize> {
        self.venue_reqs.iter().enumerate().position(|(i, v)| {
            !self.used_reqs[i] && v.kind() == c.kind() && v.time_ms >= c.time_ms && test(v)
        })
    }

    /// The first unused client reply that follows `from` and passes `test`.
    fn find_reply(&self, from: &Frame, test: impl Fn(&Frame) -> bool) -> Option<usize> {
        self.client_reps
            .iter()
            .enumerate()
            .position(|(i, r)| !self.used_reps[i] && r.time_ms >= from.time_ms && test(r))
    }

    fn link(&mut self, order: usize, client_id: &str, venue_id: &str) {
        if client_id.is_empty() || venue_id.is_empty() {
            return;
        }
        let maps = &mut self.orders[order];
        maps.to_venue.insert(client_id.into(), venue_id.into());
        maps.to_client.insert(venue_id.into(), client_id.into());
        self.by_client.insert(client_id.into(), order);
        self.by_venue.insert(venue_id.into(), order);
    }

    fn add_order(&mut self) -> usize {
        self.orders.push(Order::default());
        self.orders.len() - 1
    }

    fn reject_of(&self, c: &Frame) -> Option<usize> {
        let id = c.get(11);
        self.find_reply(c, |r| match r.kind() {
            "8" => {
                r.get(11) == id && exec_meaning(&r.msg, self.client_ver) == ExecMeaning::Rejected
            }
            "9" => r.get(11) == id,
            "j" => match r.msg.get(379) {
                Some(reference) => reference == id,
                None => r.get(372) == c.kind() && r.msg.get(45).is_none_or(|seq| seq == c.get(34)),
            },
            "3" => !c.get(34).is_empty() && r.get(45) == c.get(34),
            _ => false,
        })
    }

    /// Whether the OMS rejected `c` before it could have sent `candidate`. Uses up the reject.
    fn rejected_first(&mut self, c: &Frame, candidate: Option<usize>) -> bool {
        let Some(reject) = self.reject_of(c) else {
            return false;
        };
        let first =
            candidate.is_none_or(|i| self.client_reps[reject].time_ms < self.venue_reqs[i].time_ms);
        if first {
            self.used_reps[reject] = true;
        }
        first
    }

    fn dropped(&mut self, c: &Frame) {
        let observed = format!("ClOrdID {} never reached the venue leg", c.get(11));
        self.issue(Direction::Sent, "dma.unforwarded_request", 11, c, observed);
    }

    fn check_new_id(&mut self, v: &Frame) {
        let id = v.get(11);
        if id.is_empty() || !self.venue_ids.insert(id.to_owned()) {
            let observed = format!("Venue ClOrdID (11) missing or reused: {id:?}");
            self.issue(Direction::Received, "dma.clordid_chain", 11, v, observed);
        }
    }

    fn match_new_orders(&mut self, client_reqs: &[Frame]) {
        let mut open: Vec<&Frame> = client_reqs
            .iter()
            .filter(|f| matches!(f.kind(), "D" | "AB"))
            .collect();
        // Each pass runs over every order, so a loose match cannot take an exact one.
        open.retain(|c| {
            let id = c.get(11);
            let found = self.find_request(c, |v| !id.is_empty() && v.get(11) == id);
            found.is_none_or(|i| {
                self.accept_new(c, i);
                false
            })
        });
        for shared_terms in [3, 2] {
            open.retain(|c| {
                let found = self.find_request(c, |v| {
                    usize::from(c.same(v, 55))
                        + usize::from(c.same(v, 54))
                        + usize::from(c.same_number(v, 38))
                        >= shared_terms
                });
                // Without an exact forward, the last pass must look for an altered one before
                // a reject can count as the OMS's own.
                if (found.is_some() || shared_terms == 2) && self.rejected_first(c, found) {
                    return false;
                }
                found.is_none_or(|i| {
                    self.accept_new(c, i);
                    false
                })
            });
        }
        for c in open {
            self.dropped(c);
        }
    }

    fn accept_new(&mut self, c: &Frame, index: usize) {
        self.used_reqs[index] = true;
        let v = self.venue_reqs[index].clone();
        self.check_new_id(&v);
        self.check_terms(c, &v);
        let order = self.add_order();
        self.link(order, c.get(11), v.get(11));
    }

    fn match_mass_cancel(&mut self, c: &Frame) {
        let id = c.get(11);
        let found = self
            .find_request(c, |v| v.get(11) == id)
            .or_else(|| self.find_request(c, |v| v.same(c, 530)));
        let Some(index) = found else {
            if let Some(reply) = self.find_reply(c, |r| r.kind() == "r" && r.get(11) == id) {
                self.used_reps[reply] = true;
                self.split_cancels.push(c.clone());
            } else if !self.rejected_first(c, None) {
                self.dropped(c);
            }
            return;
        };
        self.used_reqs[index] = true;
        let v = self.venue_reqs[index].clone();
        self.mass_cancels.insert(v.get(11).into(), id.into());
        for tag in [530, 55, 54] {
            if !v.same(c, tag) {
                let expected = c.msg.get(tag).unwrap_or("missing");
                self.differs("dma.terms_mismatch", tag, &v, expected);
            }
        }
    }

    fn match_status_request(&mut self, c: &Frame) {
        let id = c.get(11);
        let order = self.by_client.get(id).copied();
        let expected = order.and_then(|o| self.orders[o].to_venue.get(id)).cloned();
        let found = self
            .find_request(c, |v| {
                Some(v.get(11)) == expected.as_deref() || v.get(11) == id
            })
            .or_else(|| {
                self.find_request(c, |v| {
                    v.same(c, 55) && v.same(c, 54) && !self.by_venue.contains_key(v.get(11))
                })
            });
        let Some(index) = found else {
            // An OMS can answer from its own order book.
            let answer = self.find_reply(c, |r| {
                r.kind() == "8"
                    && r.get(11) == id
                    && exec_meaning(&r.msg, self.client_ver) == ExecMeaning::Status
            });
            if let Some(reply) = answer {
                self.used_reps[reply] = true;
            } else if !self.rejected_first(c, None) {
                self.dropped(c);
            }
            return;
        };
        self.used_reqs[index] = true;
        let v = self.venue_reqs[index].clone();
        if let Some(expected) = expected
            && v.get(11) != expected
        {
            self.differs("dma.clordid_chain", 11, &v, &expected);
        }
    }

    /// Pair a cancel or a replace.
    fn match_change(&mut self, c: &Frame) {
        let (id, orig) = (c.get(11), c.get(41));
        let order = self.by_client.get(orig).copied();
        let expected = order
            .and_then(|o| self.orders[o].to_venue.get(orig))
            .cloned();
        let found = self
            .find_request(c, |v| !id.is_empty() && v.get(11) == id)
            .or_else(|| {
                let expected = expected.as_deref()?;
                self.find_request(c, |v| v.get(41) == expected)
            })
            .or_else(|| {
                // The chain is broken or unknown. Never take another order's request.
                self.find_request(c, |v| {
                    let owner = self.by_venue.get(v.get(41)).copied();
                    v.same(c, 55) && v.same(c, 54) && (owner.is_none() || owner == order)
                })
            });
        if self.rejected_first(c, found) {
            return;
        }
        let Some(index) = found else {
            return self.dropped(c);
        };
        self.used_reqs[index] = true;
        let v = self.venue_reqs[index].clone();
        self.check_new_id(&v);
        if let Some(expected) = &expected
            && v.get(41) != expected
        {
            self.differs("dma.clordid_chain", 41, &v, expected);
        }
        self.check_terms(c, &v);
        let order = order.unwrap_or_else(|| {
            // The order began before the saved window.
            let order = self.add_order();
            self.link(order, orig, v.get(41));
            order
        });
        self.link(order, id, v.get(11));
    }

    fn check_terms(&mut self, c: &Frame, v: &Frame) {
        for tag in TERMS {
            // An absent TimeInForce means Day. A cancel has no such terms.
            let default = (tag == 59).then_some("0");
            let sent = c.msg.get(tag).or(default);
            let forwarded = v.msg.get(tag).or(default);
            let added = matches!(tag, 44 | 59 | 99 | 432) && c.kind() != "F";
            if sent.is_none() && !added {
                continue;
            }
            let same = match tag {
                38 | 44 | 99 => qty_equal(sent, forwarded),
                _ => sent == forwarded,
            };
            if !same {
                self.differs("dma.terms_mismatch", tag, v, sent.unwrap_or("missing"));
            }
        }
        for (sent, forwarded) in legs(&c.msg.fields).into_iter().zip(legs(&v.msg.fields)) {
            let venue = self.venue_ver;
            for (tag, value) in sent
                .iter()
                .filter(|(tag, _)| leg_field(venue, v.kind(), *tag))
            {
                let actual = forwarded.iter().find(|(t, _)| t == tag).map(|(_, a)| a);
                if actual != Some(value) && !qty_equal(actual.map(String::as_str), Some(value)) {
                    let observed = format!(
                        "Leg {tag}={}, expected {value}",
                        actual.map_or("missing", String::as_str)
                    );
                    self.issue(Direction::Received, "dma.terms_mismatch", *tag, v, observed);
                }
            }
        }
        self.note_changed_tags(c, v);
    }

    /// An account, a route or a custom tag can have another value at the venue for a good reason.
    fn note_changed_tags(&mut self, c: &Frame, v: &Frame) {
        let dict = self.client_ver.dictionary();
        // Other checks cover the legs and the parties.
        let groups = dict.message(c.kind()).map_or(&[][..], |m| m.body.groups);
        let covered = groups.iter().filter(|g| matches!(g.count_tag, 453 | 555));
        // The first value of a repeated tag does not identify its group entry.
        let repeats = |frame: &Frame, tag: u32| {
            let same = frame.msg.fields.iter().filter(|(t, _)| *t == tag);
            same.count() > 1
        };
        let venue = self.venue_ver;
        for (tag, sent) in &c.msg.fields {
            let own = matches!(tag, 11 | 21 | 37 | 41 | 60 | 109)
                || TERMS.contains(tag)
                || covered.clone().any(|group| in_group(group, *tag))
                || repeats(c, *tag)
                || repeats(v, *tag)
                // A session field, or one that the venue's FIX version cannot write.
                || dict.field(*tag).is_some() && !carries(venue, v.kind(), Key::Tag(*tag))
                || v.msg.get(*tag).is_none()
                    && !writable(venue, v.kind(), *tag, sent)
                    && writable(self.client_ver, c.kind(), *tag, sent);
            if !own && v.msg.get(*tag) != Some(sent) {
                self.note(Direction::Received, "dma.changed_tag", *tag, v, c);
            }
        }
        for (key, name) in [(Key::Customer, "Customer"), (Key::Trader, "Trader")] {
            let Some(sent) = value_of(&c.msg.fields, key) else {
                continue;
            };
            let got = value_of(&v.msg.fields, key);
            if got != Some(sent) && carries(self.venue_ver, v.kind(), key) {
                self.issues.push(Issue {
                    severity: Severity::Note,
                    direction: Direction::Received,
                    rule: "dma.changed_tag",
                    tag: if self.venue_ver == Version::Fix42 {
                        109
                    } else {
                        448
                    },
                    kind: v.kind().to_owned(),
                    id: v.id,
                    observed: format!("{name} is {}, sent {sent}", got.unwrap_or("missing")),
                });
            }
        }
    }

    fn note(
        &mut self,
        direction: Direction,
        rule: &'static str,
        tag: u32,
        at: &Frame,
        sent: &Frame,
    ) {
        self.issues.push(Issue {
            severity: Severity::Note,
            direction,
            rule,
            tag,
            kind: at.kind().to_owned(),
            id: at.id,
            observed: format!("{}, sent {}", at.shown(tag), sent.shown(tag)),
        });
    }

    /// Whether `v` cancels one known order for an earlier mass cancel with that scope.
    fn is_split_cancel(&self, v: &Frame) -> bool {
        v.kind() == "F"
            && self.by_venue.contains_key(v.get(41))
            && self.split_cancels.iter().any(|c| {
                v.time_ms >= c.time_ms
                    && [55, 54]
                        .iter()
                        .all(|&tag| c.msg.get(tag).is_none() || c.same(v, tag))
            })
    }

    /// Whether `v` answers a status request that the OMS sent for its own use.
    fn answers_own_query(&mut self, v: &Frame) -> bool {
        if v.kind() != "8" || exec_meaning(&v.msg, self.venue_ver) != ExecMeaning::Status {
            return false;
        }
        let query = self
            .own_queries
            .iter()
            .position(|q| q.time_ms <= v.time_ms && q.same(v, 11));
        query.is_some_and(|at| {
            self.own_queries.remove(at);
            true
        })
    }

    fn report_unmatched_requests(&mut self) {
        for (i, v) in self.venue_reqs.clone().iter().enumerate() {
            // An OMS can ask for the state of an order that it forwarded.
            if self.used_reqs[i] || self.is_split_cancel(v) {
                continue;
            }
            if v.kind() == "H" && self.by_venue.contains_key(v.get(11)) {
                self.own_queries.push(v.clone());
                continue;
            }
            let observed = format!("ClOrdID {} has no matching client request", v.get(11));
            self.issue(
                Direction::Received,
                "dma.unsolicited_venue_request",
                11,
                v,
                observed,
            );
        }
    }

    fn match_replies(&mut self, venue_reps: &[Frame]) {
        // Pair exact copies first, so a dropped report does not shift every later pair.
        let mut pairs: Vec<Option<usize>> = vec![None; venue_reps.len()];
        for exact in [true, false] {
            for (pair, v) in pairs.iter_mut().zip(venue_reps) {
                if pair.is_none() {
                    *pair = self.pair_reply(v, exact);
                    if let Some(index) = *pair {
                        self.used_reps[index] = true;
                    }
                }
            }
        }
        for (pair, v) in pairs.into_iter().zip(venue_reps) {
            if let Some(index) = pair {
                let c = self.client_reps[index].clone();
                self.check_reply(v, &c);
            } else if !self.answers_own_query(v) {
                let observed = format!("{} was never relayed to the client", v.shown(11));
                self.issue(Direction::Sent, "dma.unrelayed_reply", 11, v, observed);
            }
        }
    }

    fn order_of(&self, v: &Frame) -> Option<usize> {
        [11, 41, 379]
            .iter()
            .find_map(|&tag| self.by_venue.get(v.get(tag)).copied())
    }

    /// The client ClOrdID that must stand for the venue ClOrdID in `tag`.
    fn client_id(&self, v: &Frame, tag: u32) -> Option<&str> {
        let id = v.get(tag);
        self.mass_cancels.get(id).map(String::as_str).or_else(|| {
            let order = self.by_venue.get(id)?;
            self.orders[*order].to_client.get(id).map(String::as_str)
        })
    }

    fn pair_reply(&self, v: &Frame, exact: bool) -> Option<usize> {
        let order = self.order_of(v);
        if v.kind() == "j" {
            let id = self.client_id(v, 379);
            let same = |r: &Frame| {
                r.kind() == "j"
                    && r.same(v, 372)
                    && (!exact || r.msg.get(379).is_none_or(|got| Some(got) == id))
            };
            if exact {
                return self.find_reply(v, same);
            }
            // An OMS can turn a business reject into an order or cancel reject.
            return self.find_reply(v, |r| {
                same(r)
                    || (id == Some(r.get(11))
                        && (r.kind() == "9"
                            || exec_meaning(&r.msg, self.client_ver) == ExecMeaning::Rejected))
            });
        }
        let meaning = exec_meaning(&v.msg, self.venue_ver);
        let expected = self.client_id(v, 11);
        if exact && v.kind() == "9" {
            // An OMS can reject a cancel itself once the order is filled, before the venue does.
            // Each request ID is unique, so the earlier reject still answers this request.
            return self.client_reps.iter().enumerate().position(|(i, r)| {
                !self.used_reps[i]
                    && r.kind() == "9"
                    && r.get(11) == expected.unwrap_or_else(|| v.get(11))
            });
        }
        self.find_reply(v, |r| {
            if r.kind() != v.kind()
                || (v.kind() == "8" && exec_meaning(&r.msg, self.client_ver) != meaning)
            {
                return false;
            }
            let same_state = v.kind() != "8"
                || [14, 31, 32].iter().all(|&tag| r.same_number(v, tag)) && r.same(v, 54);
            let id = r.get(11);
            if exact {
                return same_state && id == expected.unwrap_or_else(|| v.get(11));
            }
            match (order, self.by_client.get(id)) {
                (Some(order), Some(&owner)) => order == owner,
                // The order began before the saved window, so only its state can pair it.
                (None, None) if expected.is_none() => same_state && r.same(v, 55),
                _ => expected == Some(id),
            }
        })
    }

    fn check_reply(&mut self, v: &Frame, c: &Frame) {
        if v.kind() != c.kind() {
            return;
        }
        if v.kind() == "j" {
            if !v.same(c, 380) {
                self.differs("dma.state_mismatch", 380, c, v.get(380));
            }
            if let Some(expected) = self.client_id(v, 379).map(str::to_owned)
                && c.msg.get(379).is_some_and(|id| id != expected)
            {
                self.differs("dma.clordid_chain", 379, c, &expected);
            }
            return;
        }
        for tag in [11, 41] {
            // A venue ID that the client never requested is the OMS's own cancel. The client
            // then sees an unsolicited cancel, which names no OrigClOrdID.
            if self.client_id(v, 11).is_some()
                && let Some(expected) = self.client_id(v, tag).map(str::to_owned)
                && c.get(tag) != expected
            {
                self.differs("dma.clordid_chain", tag, c, &expected);
            }
        }
        self.check_order_id(v, c);
        if v.msg.get(58).is_some() && c.msg.get(58).is_none() {
            self.note(Direction::Received, "dma.changed_tag", 58, c, v);
        }
        if let (Some(sent), Some(got)) = (v.msg.get(60), c.msg.get(60))
            && !same_time(sent, got)
        {
            self.note(Direction::Received, "dma.changed_tag", 60, c, v);
        }
        match v.kind() {
            "8" => self.check_execution(v, c),
            "9" => {
                self.check_state(v, c, &[39, 434]);
                self.check_present(v, c, &[102]);
            }
            _ => self.check_state(v, c, &[530, 531]),
        }
    }

    /// An order keeps its OrderID (37). Only a replace can give it a new one.
    fn check_order_id(&mut self, v: &Frame, c: &Frame) {
        if !matches!(v.kind(), "8" | "9") || matches!(c.get(37), "" | "NONE") {
            return;
        }
        let Some(order) = self.order_of(v) else {
            return;
        };
        let replaced =
            v.kind() == "8" && exec_meaning(&v.msg, self.venue_ver) == ExecMeaning::Replaced;
        let old = self.orders[order]
            .client_order_id
            .replace(c.get(37).to_owned());
        if let Some(old) = old.filter(|old| old != c.get(37)) {
            if replaced {
                self.issues.push(Issue {
                    severity: Severity::Note,
                    direction: Direction::Received,
                    rule: "dma.changed_tag",
                    tag: 37,
                    kind: c.kind().to_owned(),
                    id: c.id,
                    observed: format!("{}, was {old} before the replace", c.shown(37)),
                });
            } else {
                self.differs("dma.state_mismatch", 37, c, &old);
            }
        }
    }

    /// Compares fields that a report can leave out.
    fn check_present(&mut self, v: &Frame, c: &Frame, tags: &[u32]) {
        for &tag in tags {
            if v.msg.get(tag).is_some() && c.msg.get(tag).is_some() {
                self.check_state(v, c, &[tag]);
            }
        }
    }

    fn check_state(&mut self, v: &Frame, c: &Frame, tags: &[u32]) {
        for &tag in tags {
            if !v.same_number(c, tag) {
                let expected = v.msg.get(tag).unwrap_or("missing");
                self.differs("dma.state_mismatch", tag, c, expected);
            }
        }
    }

    fn check_execution(&mut self, v: &Frame, c: &Frame) {
        let meaning = exec_meaning(&v.msg, self.venue_ver);
        if !status_matches(
            v.get(39),
            self.venue_ver,
            c.get(39),
            self.client_ver,
            &meaning,
        ) {
            self.differs("dma.state_mismatch", 39, c, v.get(39));
        }
        self.check_state(v, c, &[14, 151, 6]);
        self.check_present(v, c, &[38, 40, 44, 59, 99]);
        for tag in [54, 55] {
            if v.msg.get(tag).is_some() {
                self.check_state(v, c, &[tag]);
            }
        }
        if matches!(meaning, ExecMeaning::Trade | ExecMeaning::Correct) {
            self.check_state(v, c, &[32, 31]);
        }
        let Some(order) = self.order_of(v) else {
            return;
        };
        if matches!(meaning, ExecMeaning::Bust | ExecMeaning::Correct)
            && let Some(expected) = self.orders[order].execs.get(v.get(19)).cloned()
            && c.get(19) != expected
        {
            self.differs("dma.state_mismatch", 19, c, &expected);
        }
        let known = &mut self.orders[order];
        known.execs.insert(v.get(17).into(), c.get(17).into());
        known
            .relayed
            .push((meaning, c.get(14).into(), c.get(151).into()));
    }

    /// The OMS reported New because the venue filled the order with no acknowledgement.
    fn implied_new(&self, c: &Frame, meaning: &ExecMeaning) -> bool {
        *meaning == ExecMeaning::New
            && self.by_client.get(c.get(11)).is_some_and(|&order| {
                self.orders[order]
                    .relayed
                    .first()
                    .is_some_and(|(first, ..)| *first == ExecMeaning::Trade)
            })
    }

    fn report_unmatched_replies(&mut self) {
        let mut execs = HashSet::new();
        for (i, c) in self.client_reps.clone().iter().enumerate() {
            let meaning = exec_meaning(&c.msg, self.client_ver);
            let exec = c.get(17);
            if c.kind() == "8"
                && meaning != ExecMeaning::Status
                && !exec.is_empty()
                && !execs.insert(exec.to_owned())
            {
                let observed = format!("ExecID (17) reused: {exec:?}");
                self.issue(Direction::Received, "dma.duplicate_relay", 17, c, observed);
                continue;
            }
            // The per-leg checks already report a session Reject.
            if self.used_reps[i] || c.kind() == "3" {
                continue;
            }
            if c.kind() == "8" && meaning.is_local_pending() {
                self.issues.push(Issue {
                    severity: Severity::Note,
                    direction: Direction::Received,
                    rule: "dma.local_pending",
                    tag: 150,
                    kind: c.kind().to_owned(),
                    id: c.id,
                    observed: format!("{} {}", c.shown(150), c.shown(39)),
                });
                continue;
            }
            if c.kind() == "8" && self.implied_new(c, &meaning) {
                self.issues.push(Issue {
                    severity: Severity::Note,
                    direction: Direction::Received,
                    rule: "dma.local_new",
                    tag: 150,
                    kind: c.kind().to_owned(),
                    id: c.id,
                    observed: format!("{} {}", c.shown(150), c.shown(39)),
                });
                continue;
            }
            let repeated = c.kind() == "8"
                && self.by_client.get(c.get(11)).is_some_and(|&order| {
                    self.orders[order].relayed.iter().any(|(m, cum, leaves)| {
                        *m == meaning && cum == c.get(14) && leaves == c.get(151)
                    })
                });
            let (rule, tag) = if repeated {
                ("dma.duplicate_relay", 17)
            } else {
                ("dma.extra_client_report", 11)
            };
            let observed = format!("{} has no venue reply of its own", c.shown(11));
            self.issue(Direction::Received, rule, tag, c, observed);
        }
    }
}

fn kind_label(kind: &str) -> String {
    match kind {
        "D" => "NewOrderSingle (35=D)".into(),
        "F" => "OrderCancelRequest (35=F)".into(),
        "G" => "OrderCancelReplaceRequest (35=G)".into(),
        "H" => "OrderStatusRequest (35=H)".into(),
        "q" => "OrderMassCancelRequest (35=q)".into(),
        "r" => "OrderMassCancelReport (35=r)".into(),
        "j" => "BusinessMessageReject (35=j)".into(),
        "AB" => "NewOrderMultileg (35=AB)".into(),
        "AC" => "MultilegOrderCancelReplace (35=AC)".into(),
        "8" => "ExecutionReport (35=8)".into(),
        "9" => "OrderCancelReject (35=9)".into(),
        other => format!("35={other}"),
    }
}

fn copy_for(rule: &str, kind: &str) -> (String, &'static str, &'static str, &'static str) {
    let label = kind_label(kind);
    match rule {
        "dma.unforwarded_request" => (
            format!("OMS did not forward {label} to the venue leg"),
            "A client request was sent on the inbound leg, but no matching request arrived on the venue leg and no reject was returned to the client.",
            "The client's order, cancel, or replace is silently dropped by the OMS.",
            "Check OMS routing rules, risk filters, and outbound session connectivity for this order.",
        ),
        "dma.unsolicited_venue_request" => (
            format!("OMS sent an unsolicited {label} to the venue leg"),
            "The venue leg received an order message that does not match any request sent on the client leg.",
            "Duplicate or phantom outbound requests can create unintended market exposure.",
            "Check OMS retry logic, routing fan-out, and whether another client session shares this venue leg.",
        ),
        "dma.terms_mismatch" => (
            format!("OMS altered order terms when forwarding {label}"),
            "One or more order terms (Symbol, Side, OrderQty, OrdType, Price, StopPx, TimeInForce, or legs) differ between the client and venue legs.",
            "The venue executes different terms than the client instructed.",
            "Compare the client and venue messages side by side and fix the OMS field mapping.",
        ),
        "dma.clordid_chain" => (
            format!("ClOrdID / OrigClOrdID chain mismatch on {label}"),
            "A forwarded request or relayed report has a missing, reused, or incorrectly mapped ClOrdID (11) or OrigClOrdID (41).",
            "Broken ClOrdID chains cause cancel/replace rejects or orphan fills in the client system.",
            "Ensure the OMS maintains a 1-to-1 ClOrdID/OrigClOrdID mapping across every order mutation.",
        ),
        "dma.unrelayed_reply" => (
            format!("OMS did not relay venue {label} to the client leg"),
            "The venue sent an execution or cancel/mass-cancel/business report, but no matching report reached the client leg.",
            "The client misses fills, cancels, or rejects and its position diverges from the venue.",
            "Check OMS inbound reply processing, FIX version translation, and client session state.",
        ),
        "dma.duplicate_relay" => (
            format!("OMS relayed duplicate {label} or reused ExecID (17)"),
            "The client leg received a duplicate execution report or a repeated ExecID (17).",
            "Duplicate fills double-count positions and PnL in downstream systems.",
            "Ensure each venue execution is relayed once with a unique client ExecID (17).",
        ),
        "dma.state_mismatch" => (
            format!("OMS altered execution state when relaying {label}"),
            "The client report disagrees with the venue reply on OrdStatus (39), CumQty (14), LeavesQty (151), AvgPx (6), LastQty (32), LastPx (31), ExecRefID (19), the order terms, or the reject code, or the client's OrderID (37) changed.",
            "Client order state and trade economics diverge from the venue.",
            "Inspect the venue and client reports with Compare and fix the OMS state or FIX version translation.",
        ),
        "dma.changed_tag" => (
            format!("OMS changed or dropped a field on {label}"),
            "A field that both sides can map, such as the account, the route, a custom tag, the reject text or the time, differs between the legs.",
            "FIX allows this, but a wrong mapping sends an order to the wrong account, desk or route.",
            "Compare the two messages. If the new value is right, enter it in the test profile of the OMS regression suite.",
        ),
        "dma.local_new" => (
            format!("OMS sent its own New {label} before the first fill"),
            "The venue filled the order with no acknowledgement, and the OMS told the client New first.",
            "Clients can expect a New before a fill, so this usually helps them.",
            "No fix needed if your client specification allows it.",
        ),
        "dma.local_pending" => (
            format!("OMS sent its own pending {label} to the client"),
            "The client received a Pending New, Pending Cancel, or Pending Replace report that did not come from the venue leg.",
            "Many OMSes emit local pending acknowledgements; verify this matches your client specification.",
            "No fix needed if local pending acknowledgements are intended.",
        ),
        _ => (
            format!("Unexpected {label} on the client leg"),
            "The client leg received a report that does not correspond to any venue reply or OMS-originated reject.",
            "Unmatched reports can corrupt client order state.",
            "Verify where this report originated in the OMS.",
        ),
    }
}

/// This text shows in Private mode, so it holds no message values.
fn expected_for(rule: &str) -> &'static str {
    match rule {
        "dma.unforwarded_request" => {
            "A matching request on the venue leg, or a reject to the client"
        }
        "dma.unsolicited_venue_request" => "One client request for each venue request",
        "dma.terms_mismatch" => "The terms that the client sent",
        "dma.clordid_chain" => "Unique, linked ClOrdID (11) and OrigClOrdID (41) on each leg",
        "dma.unrelayed_reply" => "A matching reply on the client leg",
        "dma.duplicate_relay" => "Each execution relayed once, with a unique ExecID (17)",
        "dma.state_mismatch" => "The state that the venue sent",
        "dma.changed_tag" => "The value of the other leg, or an agreed mapping",
        "dma.local_pending" | "dma.local_new" => "Optional acknowledgement from the OMS",
        _ => "One venue reply or OMS reject for each client report",
    }
}

fn group_issues(issues: Vec<Issue>) -> Vec<Problem> {
    let mut groups: BTreeMap<_, Problem> = BTreeMap::new();
    for issue in issues {
        let key = (
            issue.severity,
            issue.rule,
            issue.tag,
            issue.kind.clone(),
            issue.direction,
        );
        let problem = groups.entry(key).or_insert_with(|| {
            let (title, what, why, fix) = copy_for(issue.rule, &issue.kind);
            Problem {
                severity: issue.severity,
                fix_first: false,
                area: Area::Order,
                direction: issue.direction,
                rule: issue.rule.into(),
                tag: Some(issue.tag),
                message: kind_label(&issue.kind),
                kind: issue.kind,
                public: false,
                title,
                what: what.into(),
                why: why.into(),
                fix: fix.into(),
                expected: expected_for(issue.rule).into(),
                hits: Vec::new(),
            }
        });
        problem.hits.push(Hit {
            id: issue.id,
            observed: issue.observed,
        });
    }
    groups.into_values().collect()
}

#[cfg(test)]
mod tests;
