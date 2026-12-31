//! OMS regression suite for a DMA OMS. FIXTester is the client on the OMS inbound leg and the
//! venue on its outbound leg. Each scenario drives one order and checks that the OMS forwards
//! each client request and relays each venue reply exactly once with the same order state. In the
//! faulty groups FIXTester sends wrong messages, and [`faulty`] judges the reaction.
mod drive;
#[cfg(test)]
mod error_tests;
mod faulty;
#[cfg(test)]
mod field_tests;
mod mix;
#[cfg(test)]
mod mix_tests;
mod order;
mod outage;
#[cfg(test)]
mod outage_tests;
mod profile;
mod script;
#[cfg(test)]
mod tests;

pub use drive::{CaseId, Config, Line, Mixed, Outcome, ScenarioResult, SuiteReport};
pub(crate) use drive::{Legs, Plan, run_suite};
pub use mix::ORDERS_MAX;
pub use outage::{Break, Outage};
pub use profile::{Input, Layer, Level, SuiteProfile, System, TagValue};
pub(crate) use profile::{Key, carries, in_group, leg_field, writable};
pub use script::{Entry, Scenario, ScenarioGroup};

use crate::dialect::Dialect;
use crate::model::execution::{Action, format_qty, parse_qty};
use fix_dict::Version;
use order::{Order, Pending, Report, SCALE, Special};
use profile::{Rule, Want};
use script::{Request, Step};
use serde::Serialize;
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;

/// How long a scenario waits after its last step for a late duplicate.
pub const SETTLE_MS: u64 = 500;
/// Session messages that the suite leaves to the session engine.
const ADMIN: [&str; 6] = ["0", "1", "2", "4", "5", "A"];
/// Tags that the suite sets on client requests.
pub const MANAGED: [u32; 16] = [
    11, 38, 40, 41, 44, 54, 55, 59, 60, 99, 432, 530, 555, 600, 623, 624,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Leg {
    Client,
    Venue,
}

impl Leg {
    fn index(self) -> usize {
        self as usize
    }
}

/// One decoded application message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub kind: String,
    pub fields: Vec<(u32, String)>,
}

impl Msg {
    pub fn parse(dialect: impl Into<Dialect>, bytes: &[u8]) -> Option<Self> {
        let mut decoder = dialect.into().decoder();
        let message = decoder.decode(bytes).ok()?;
        Some(Self {
            kind: String::from_utf8_lossy(message.msg_type()).into_owned(),
            fields: message
                .fields()
                .iter()
                .map(|(tag, value)| (tag, String::from_utf8_lossy(value).into_owned()))
                .collect(),
        })
    }

    pub fn get(&self, tag: u32) -> Option<&str> {
        self.fields
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, v)| v.as_str())
    }

    fn summary(&self) -> String {
        let mut text = format!("35={}", self.kind);
        for tag in [150, 39, 11, 41, 14, 151] {
            if let Some(value) = self.get(tag) {
                let _ = write!(text, " {tag}={value}");
            }
        }
        text
    }

    /// A pending report that some OMSes send on their own before the venue replies.
    fn local_pending(&self) -> bool {
        let pending = |tag| self.get(tag).is_some_and(|v| matches!(v, "A" | "6" | "E"));
        self.kind == "8" && pending(150) && pending(39)
    }
}

/// A message that the suite sends on one leg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Out {
    pub leg: Leg,
    pub kind: &'static str,
    pub fields: Vec<(u32, String)>,
}

/// The order terms, tags, expected values and timing for one scenario.
#[derive(Debug, Clone)]
pub struct Options {
    pub symbol: String,
    pub side: String,
    pub qty: u64,
    pub price: String,
    /// Instrument tags other than the symbol.
    pub instrument: Vec<TagValue>,
    /// The legs of a multileg order. Empty for two made-up legs.
    pub legs: Vec<Vec<(u32, String)>>,
    pub customer: String,
    pub trader: String,
    /// The price step in millionths, and the smallest quantity step.
    pub tick: u128,
    pub lot: u64,
    pub extra: Vec<TagValue>,
    pub venue_extra: Vec<TagValue>,
    /// The instrument of the faulty order, if the scenario has one of its own.
    pub faulty_instrument: Option<faulty::Instrument>,
    /// Whether the OMS itself must refuse a faulty request. `None` leaves it to the scenario.
    pub oms_refuses: Option<bool>,
    /// What each leg must receive, by [`Leg`].
    pub rules: [Vec<Rule>; 2],
    pub reply_ms: u64,
    /// The deadline for a person who answers cancels and replaces in the OMS.
    pub people_ms: Option<u64>,
    pub client: Version,
    pub venue: Version,
    /// Makes ClOrdID, OrderID, and ExecID values unique across runs.
    pub prefix: String,
    pub utc_ms: u64,
}

impl Options {
    pub fn check(&self) -> crate::Result<u128> {
        self.check_terms(false)
    }

    fn check_terms(&self, preflight: bool) -> crate::Result<u128> {
        let fail = |text: &str| Err(crate::invalid(text));
        if self.symbol.trim().is_empty() {
            return fail("Enter a symbol.");
        }
        if !matches!(self.side.as_str(), "1" | "2" | "5" | "6") {
            return fail("Choose Buy (1), Sell (2), Sell short (5) or Sell short exempt (6).");
        }
        // Setup expires the order without splitting it into partial fills.
        if self.lot == 0 || self.qty == 0 || !self.qty.is_multiple_of(self.lot) {
            return Err(crate::invalid(format!(
                "Enter a positive quantity in whole lots (lot size {}).",
                self.lot
            )));
        }
        let step = self.lot.saturating_mul(10);
        if !preflight && (self.qty < step || !self.qty.is_multiple_of(step)) {
            return Err(crate::invalid(format!(
                "Enter a quantity that is a multiple of {step} (10 lots). Each partial fill is then a whole lot and each expected AvgPx an exact decimal.",
            )));
        }
        if self.reply_ms == 0 {
            return fail("Enter a reply deadline above 0 ms.");
        }
        profile::check_tags(self)?;
        match parse_qty(&self.price) {
            Some(price) if price > 0 && price.is_multiple_of(self.tick) => Ok(price),
            Some(price) if price > 0 => fail("Enter a limit price that is a multiple of the tick."),
            _ => fail("Enter a limit price above 0 with at most 6 decimals."),
        }
    }
}

#[derive(Debug, Clone)]
enum Wait {
    Venue(Request),
    Client(Box<Report>),
    /// A faulty request needs a refusal.
    Refusal(Box<faulty::BadRequest>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub pass: bool,
    /// The OMS refused a request itself, so the venue steps never ran.
    pub declined: bool,
    pub reason: String,
    pub notes: Vec<String>,
    pub differences: Vec<Difference>,
}

/// A field that the OMS changed, where FIX allows the change. The profile can say what is right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Difference {
    pub leg: Leg,
    /// The name and tag, for example `Account (1)`.
    pub field: String,
    /// The name of the field in the expected values of the profile.
    pub key: String,
    pub sent: String,
    pub received: Option<String>,
    #[serde(skip)]
    pub msg: Msg,
}

impl std::fmt::Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} on the {} leg: {} is {}, sent {:?}.",
            kind_name(&self.msg.kind),
            leg_name(self.leg),
            self.field,
            shown(self.received.as_deref()),
            self.sent
        )
    }
}

/// One scenario as a pure state machine. The caller owns the sockets and the clock.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent facts.
pub struct Run<'a> {
    options: &'a Options,
    title: &'static str,
    steps: &'static [Step],
    index: usize,
    order: Order,
    step: usize,
    waiting: Option<(Wait, u64)>,
    /// The venue goes on without the relay of its last reply, because a leg is down.
    ahead: bool,
    /// What the client must receive after `waiting`, with the venue message that it relays.
    later: VecDeque<(Wait, Vec<(u32, String)>)>,
    inbox: [VecDeque<Msg>; 2],
    failure: Option<String>,
    notes: Vec<String>,
    differences: Vec<Difference>,
    /// The last message that the suite sent. Its fields are what the other leg must see.
    sent: Vec<(u32, String)>,
    /// The OrderID (37) on the last client report.
    client_order: Option<String>,
    /// The instrument tags, other than the symbol, that the venue received.
    venue_instrument: Vec<TagValue>,
    end: Option<u64>,
    serial: u32,
    client_execs: Vec<String>,
    /// The ClOrdID of the last client request.
    asked: String,
    declined: Option<String>,
    /// `declined` is an answer of the OMS, not a deadline of a person.
    refused: bool,
    /// An outage test ended before this order was finished.
    abandoned: bool,
    /// The client can get a pending report of the OMS in place of the venue's.
    own_pending: bool,
    /// The ClOrdID on the last pending report that relayed nothing.
    pending_seen: Option<String>,
    /// The script stopped, and the OMS still answers the client on its own.
    ignore_rest: bool,
    faulty: faulty::Faulty,
    /// How many more steps a mix lets this run start. `None` for a run on its own.
    turns: Option<usize>,
    /// The script is over, and the venue cancels what it left open. Only a mix does this.
    closing: bool,
}

impl<'a> Run<'a> {
    /// `options` must pass [`Options::check`].
    pub fn new(options: &'a Options, scenario: Scenario, index: usize) -> Self {
        let price = parse_qty(&options.price).unwrap_or(SCALE);
        let spec = scenario.spec();
        let expire_date = (spec.tif == "6").then(|| utc_date(options.utc_ms));
        let order = Order::new(
            options,
            price,
            spec,
            expire_date,
            format!("{}-{index}-V", options.prefix),
        );
        Self {
            options,
            title: scenario.title(),
            steps: scenario.steps(),
            index,
            order,
            step: 0,
            waiting: None,
            ahead: false,
            later: VecDeque::new(),
            inbox: [VecDeque::new(), VecDeque::new()],
            failure: None,
            notes: Vec::new(),
            differences: Vec::new(),
            sent: Vec::new(),
            client_order: None,
            venue_instrument: Vec::new(),
            end: None,
            serial: 0,
            client_execs: Vec::new(),
            asked: String::new(),
            declined: None,
            refused: false,
            abandoned: false,
            own_pending: false,
            pending_seen: None,
            ignore_rest: false,
            faulty: faulty::Faulty::new(scenario),
            turns: None,
            closing: false,
        }
    }

    /// The setup check: this scenario's order and settings, but the venue only acknowledges the
    /// order and then expires it, so that nothing stays open.
    pub fn preflight(options: &'a Options, scenario: Scenario, index: usize) -> Self {
        Self {
            steps: Scenario::Expire.steps(),
            // The setup check sends no faulty message, also for a faulty scenario.
            faulty: faulty::Faulty::default(),
            ..Self::new(options, scenario, index)
        }
    }

    pub fn received(&mut self, leg: Leg, msg: Msg) {
        if ADMIN.contains(&msg.kind.as_str()) {
            return;
        }
        let scripted = self.steps.contains(&Step::Client(Request::Status));
        let known = msg
            .get(11)
            .is_some_and(|id| self.order.venue.used.iter().any(|used| used == id));
        if leg == Leg::Venue && msg.kind == "H" && known && !scripted {
            // An OMS can ask for the state of its own order, for example after a timeout.
            self.notes.push(format!(
                "The OMS asked the venue for the order status: {}",
                msg.summary()
            ));
            return;
        }
        if self.told_the_venue(leg, &msg) {
            return;
        }
        if self.faulty.closes && leg == Leg::Venue && matches!(msg.kind.as_str(), "D" | "AB") {
            self.faulty.at_venue.push(msg.clone());
        }
        self.inbox[leg.index()].push_back(msg);
    }

    pub fn done(&self, now: u64) -> bool {
        self.end.is_some_and(|end| now >= end) && self.faulty.closes == self.faulty.closed
    }

    pub fn verdict(&self) -> Verdict {
        Verdict {
            pass: self.failure.is_none() && self.declined.is_none(),
            declined: self.failure.is_none() && self.declined.is_some(),
            reason: self
                .failure
                .clone()
                .or_else(|| self.declined.clone())
                .unwrap_or_else(|| {
                    if self.faulty.said.is_empty() {
                        "Each request and reply was relayed once.".into()
                    } else {
                        self.faulty.said.join(" ")
                    }
                }),
            notes: self.notes.clone(),
            differences: self.differences.clone(),
        }
    }

    /// Advance the scenario. Call after each received message and at least every few ms.
    #[allow(clippy::too_many_lines)] // One flat arm for each state.
    pub fn poll(&mut self, now: u64) -> Vec<Out> {
        let mut out = Vec::new();
        loop {
            if let Some(end) = self.end {
                if self.faulty.closes && self.faulty.closed {
                    // FIXTester closes the orders of a failed script. The reports are no test.
                    return out;
                }
                if self.failure.is_none()
                    && !self.ignore_rest
                    && let Err(reason) = self.sweep()
                {
                    self.failure = Some(reason);
                }
                if self.faulty.closes && now >= end {
                    self.finish_faulty(now, &mut out);
                }
                return out;
            }
            if self.waiting.is_none()
                && let Some((wait, sent)) = self.later.pop_front()
            {
                let deadline = self.deadline(&wait, now);
                self.sent = sent;
                self.waiting = Some((wait, deadline));
            }
            if let Some((wait, deadline)) = self.waiting.take() {
                if self.split_mass_cancel(&wait, now) {
                    continue;
                }
                let wait = match wait {
                    Wait::Refusal(request) => {
                        if self.poll_refusal(request, deadline, now, &mut out) {
                            continue;
                        }
                        return out;
                    }
                    wait => wait,
                };
                match self.take(&wait) {
                    Taken::Match(msg) => {
                        if let Err(reason) = self.check(&wait, &msg) {
                            self.fail(now, reason);
                        }
                    }
                    Taken::Unexpected(reason) => self.fail(now, reason),
                    Taken::Empty if self.own_answer(&wait, now) => {}
                    Taken::Empty if self.knows_pending(&wait) => {}
                    Taken::Empty if now >= deadline && self.answered_by_person(&wait) => {
                        self.decline(
                            now,
                            format!(
                                "No {} before the person's deadline. A person answers it in the OMS, so this is not a fault.",
                                describe(&wait, self.options, self.order.spec.multileg),
                            ),
                        );
                    }
                    Taken::Empty if now >= deadline => {
                        let mut reason = format!(
                            "No {} within {} ms.",
                            describe(&wait, self.options, self.order.spec.multileg),
                            self.options.reply_ms
                        );
                        if matches!(wait, Wait::Venue(_))
                            && let Some(msg) = self.inbox[Leg::Client.index()].back()
                        {
                            let _ = write!(reason, " The client received {}.", msg.summary());
                        }
                        self.fail(now, reason);
                    }
                    Taken::Empty => {
                        self.waiting = Some((wait, deadline));
                        if !self.ahead {
                            return out;
                        }
                    }
                }
                if self.waiting.is_none() {
                    continue;
                }
            }
            // The cancel that closes an order is the last step, so nothing waits for another turn.
            if self.turns == Some(0) && !self.closing {
                return out;
            }
            let Some(step) = self.next_step() else {
                self.end = Some(now + SETTLE_MS);
                continue;
            };
            self.turns = self.turns.map(|turns| turns - 1);
            self.step += 1;
            self.faulty.sent |= step.is_faulty();
            match step {
                Step::Client(_) | Step::ResentNew => {
                    let request = match step {
                        Step::Client(request) => request,
                        _ => Request::New,
                    };
                    if request == Request::New {
                        self.client_order = None;
                    }
                    let request_out = match step {
                        Step::ResentNew => self.resend_new(false, now),
                        _ => self.request(request, now),
                    };
                    if request == Request::New {
                        self.faulty.last_new.clone_from(&request_out.fields);
                    }
                    self.sent.clone_from(&request_out.fields);
                    out.push(request_out);
                    let wait = Wait::Venue(request);
                    self.waiting = Some((wait.clone(), self.deadline(&wait, now)));
                }
                Step::Venue(reply) => {
                    self.settle_local_pending();
                    let report = self.order.apply(reply);
                    let reply_out = self.venue_out(&report, now);
                    if report.last.is_some() {
                        self.faulty.last_fill.clone_from(&reply_out.fields);
                    }
                    if report.reference.is_none() {
                        let exec = value_of(&reply_out.fields, Key::Tag(17)).map(str::to_owned);
                        self.faulty.correct.extend(exec);
                    }
                    self.later
                        .push_back((Wait::Client(Box::new(report)), reply_out.fields.clone()));
                    out.push(reply_out);
                }
                Step::ResendNew => out.push(self.resend_new(true, now)),
                Step::Bad(bad) => {
                    let (request_out, request) = self.bad_request(bad, now);
                    out.push(request_out);
                    let deadline = self.refusal_deadline(&request, now);
                    self.waiting = Some((Wait::Refusal(request), deadline));
                }
                Step::Answer => self.answer_held(now),
                Step::Odd(odd) => {
                    self.settle_local_pending();
                    out.push(self.odd_report(odd, now));
                }
                Step::Fresh => self.start_fresh(),
            }
        }
    }

    fn deadline(&self, wait: &Wait, now: u64) -> u64 {
        match self.options.people_ms {
            _ if self.ahead => u64::MAX,
            Some(ms) if self.answered_by_person(wait) => now + ms,
            _ => now + self.options.reply_ms,
        }
    }

    fn venue_out(&mut self, report: &Report, now: u64) -> Out {
        let exec_id = self.next_id("E");
        if report.action.has_trade_values()
            && report.reference.is_none()
            && let Some(fill) = self.order.fills.last_mut()
        {
            exec_id.clone_into(&mut fill.venue_exec);
        }
        let mut fields =
            self.order
                .venue_report(report, self.options.venue, &exec_id, &self.time(now));
        self.append_venue_extra(report.kind(), &mut fields);
        Out {
            leg: Leg::Venue,
            kind: report.kind(),
            fields: faulty::can_send(fields),
        }
    }

    /// The next step of the script. In a mix, the venue then cancels an order that is still open.
    fn next_step(&mut self) -> Option<Step> {
        if let Some(&step) = self.steps.get(self.step) {
            return Some(step);
        }
        self.closing = self.turns.is_some() && !self.closing && self.order.open();
        self.closing
            .then_some(Step::Venue(script::Reply::UnsolicitedCancel))
    }

    /// Handle an answer that the OMS gave the client itself instead of forwarding the request.
    /// Call only when the venue leg has nothing to read.
    fn own_answer(&mut self, wait: &Wait, now: u64) -> bool {
        let Wait::Venue(request) = wait else {
            return false;
        };
        let version = self.options.client;
        let inbox = &mut self.inbox[Leg::Client.index()];
        let status = |m: &Msg| {
            m.kind == "8"
                && match version {
                    Version::Fix42 => m.get(20) == Some("3"),
                    Version::Fix43 | Version::Fix44 => m.get(150) == Some("I"),
                }
        };
        if *request == Request::Status
            && let Some(at) = inbox
                .iter()
                .position(|m| status(m) && m.get(11) == Some(&self.asked))
            && let Some(msg) = inbox.remove(at)
        {
            self.notes
                .push("The OMS answered the status request itself.".into());
            let report = self.order.apply(script::Reply::StatusReport);
            // The venue sent nothing that this answer could relay.
            self.sent.clear();
            // The venue's scripted status reply has no request to answer.
            self.step += 1;
            if let Err(reason) = self.check_client(&report, &msg) {
                self.fail(now, reason);
            }
            return true;
        }
        let refusal = inbox.iter().position(|m| match m.kind.as_str() {
            "r" => m.get(531) == Some("0") && m.get(11) == Some(&self.asked),
            "8" => m.get(150) == Some("8") && m.get(11) == Some(&self.asked),
            "9" => m.get(11) == Some(&self.asked),
            "j" => m.get(379).map_or_else(
                || m.get(372) == Some(venue_kind(*request, self.order.spec.multileg)),
                |id| id == self.asked,
            ),
            _ => false,
        });
        let Some(msg) = refusal.and_then(|at| inbox.remove(at)) else {
            return false;
        };
        let reason = format!(
            "The OMS refused the {} itself, so the venue steps did not run: {} {}",
            kind_name(venue_kind(*request, self.order.spec.multileg)),
            msg.summary(),
            msg.get(58).unwrap_or("(no text)")
        );
        self.refused = true;
        self.decline(now, reason);
        true
    }

    /// An OMS can cancel each order itself instead of forwarding a mass cancel.
    fn split_mass_cancel(&mut self, wait: &Wait, now: u64) -> bool {
        let split = matches!(wait, Wait::Venue(Request::MassCancel))
            && self.inbox[Leg::Venue.index()]
                .iter()
                .any(|m| m.kind == "F" && m.get(41) == Some(&self.order.venue.current));
        if split {
            self.ignore_rest = true;
            self.decline(
                now,
                "The OMS cancels each open order itself instead of forwarding the mass cancel, so the venue steps did not run. Use Analyze DMA history to check that flow.".into(),
            );
        }
        split
    }

    fn decline(&mut self, now: u64, reason: String) {
        self.declined = Some(reason);
        self.end = Some(now + SETTLE_MS);
    }

    fn answered_by_person(&self, wait: &Wait) -> bool {
        self.options.people_ms.is_some()
            && matches!(wait, Wait::Venue(request) if matches!(
                venue_kind(*request, false), "F" | "G"
            ))
    }

    fn fail(&mut self, now: u64, reason: String) {
        if self.closing {
            // The script passed. The last cancel only tidies up, so its relay is no verdict.
            self.notes.push(format!(
                "The order can still be open in the OMS. The venue canceled it after the last step. {reason}"
            ));
            self.waiting = None;
            self.ignore_rest = true;
            self.end = Some(now + SETTLE_MS);
            return;
        }
        self.waiting = None;
        if self.faulty.closes && !self.faulty.sent {
            // Another scenario judges the correct steps before the fault.
            let text =
                "The order did not get as far as the faulty message, so this is no test of it";
            return self.decline(now, format!("{text}: {reason}"));
        }
        self.failure = Some(reason);
        self.end = Some(now + SETTLE_MS);
    }

    fn next_id(&mut self, kind: &str) -> String {
        self.serial += 1;
        format!(
            "{}-{}-{kind}{}",
            self.options.prefix, self.index, self.serial
        )
    }

    fn time(&self, now: u64) -> String {
        let mut buffer = [0; 21];
        let text = fix_codec::write_utc_timestamp(
            fix_codec::UtcMillis(self.options.utc_ms + now),
            &mut buffer,
        );
        String::from_utf8_lossy(text).into_owned()
    }

    fn request(&mut self, request: Request, now: u64) -> Out {
        let kind = venue_kind(request, self.order.spec.multileg);
        let mut fields = self.request_fields(request, kind, now);
        self.asked = fields
            .iter()
            .find(|(tag, _)| *tag == 11)
            .map_or_else(String::new, |(_, id)| id.clone());
        self.append_extra(kind, &mut fields);
        Out {
            leg: Leg::Client,
            kind,
            fields,
        }
    }

    fn request_fields(
        &mut self,
        request: Request,
        kind: &'static str,
        now: u64,
    ) -> Vec<(u32, String)> {
        if request == Request::Status {
            return vec![
                (11, self.order.client.current.clone()),
                (55, self.order.symbol.clone()),
                (54, self.order.side.clone()),
            ];
        }
        let id = self.next_id("C");
        if request == Request::MassCancel {
            self.order.mass.0.clone_from(&id);
            // Only this symbol: type 7 would cancel every open order that the OMS holds.
            return vec![
                (11, id),
                (530, "1".into()),
                (55, self.order.symbol.clone()),
                (60, self.time(now)),
            ];
        }
        let (qty, price, stop_px) = self.order.terms(request);
        let mut fields = vec![(11, id.clone())];
        if request == Request::New {
            self.order.client.start(&id);
        } else {
            fields.push((41, self.order.client.current.clone()));
            self.order.client.propose(&id);
        }
        if kind != "F" {
            fields.push((21, "1".into()));
        }
        fields.extend([
            (55, self.order.symbol.clone()),
            (54, self.order.side.clone()),
            (60, self.time(now)),
            (38, qty.to_string()),
        ]);
        if kind != "F" {
            fields.push((40, self.order.spec.ord_type.to_owned()));
            if self.order.has_limit_price() {
                fields.push((44, format_qty(price)));
            }
            if let Some(stop) = stop_px {
                fields.push((99, format_qty(stop)));
            }
            fields.push((59, self.order.spec.tif.to_owned()));
            if let Some(date) = &self.order.expire_date {
                fields.push((432, date.clone()));
            }
        }
        if matches!(kind, "AB" | "AC") {
            if self.options.legs.is_empty() {
                let sym = &self.order.symbol;
                fields.extend([
                    (555, "2".into()),
                    (600, format!("{sym}-L1")),
                    (623, "1".into()),
                    (624, "1".into()),
                    (600, format!("{sym}-L2")),
                    (623, "1".into()),
                    (624, "2".into()),
                ]);
            } else {
                fields.push((555, self.options.legs.len().to_string()));
                fields.extend(self.options.legs.iter().flatten().cloned());
            }
        }
        fields
    }

    fn append_extra(&self, kind: &'static str, fields: &mut Vec<(u32, String)>) {
        let options = self.options;
        let version = options.client;
        for (tag, value) in profile::tags_for(&options.instrument, version, kind) {
            set(fields, tag, value);
        }
        let extra = profile::client_tags(&options.extra, version, kind);
        for (tag, value) in extra {
            if profile::party_tag(tag) {
                fields.push((tag, value));
            } else {
                set(fields, tag, value);
            }
        }
        if profile::carries(version, kind, Key::Customer) {
            let mut parties = Vec::new();
            crate::model::order_parties(
                version,
                &options.customer,
                &options.trader,
                fields,
                |tag, value| {
                    parties.push((tag, value.to_owned()));
                },
            );
            fields.extend(parties);
        }
    }

    /// Adds the instrument as the venue received it, and the venue tags of the profile.
    fn append_venue_extra(&self, kind: &'static str, fields: &mut Vec<(u32, String)>) {
        let options = self.options;
        let mut tags = if kind == "8" {
            self.venue_instrument.clone()
        } else {
            Vec::new()
        };
        tags.extend(options.venue_extra.iter().cloned());
        for (tag, value) in profile::tags_for(&tags, options.venue, kind) {
            set(fields, tag, value);
        }
    }

    fn take(&mut self, wait: &Wait) -> Taken {
        let leg = match wait {
            Wait::Venue(_) => Leg::Venue,
            Wait::Client(_) | Wait::Refusal(_) => Leg::Client,
        };
        while let Some(msg) = self.inbox[leg.index()].pop_front() {
            if let Wait::Client(report) = wait {
                if self.keeps_early(&msg) {
                    continue;
                }
                match self.reaction(Some(report), &msg) {
                    Some(Ok(())) => continue,
                    Some(Err(reason)) => return Taken::Unexpected(reason),
                    None => {}
                }
            } else if let Some(reason) = self.sent_copy(&msg) {
                return Taken::Unexpected(reason);
            }
            let matched = match wait {
                Wait::Refusal(_) => false,
                Wait::Venue(request) => msg.kind == venue_kind(*request, self.order.spec.multileg),
                Wait::Client(report) => {
                    msg.kind == report.kind()
                        && (report.kind() != "8"
                            || (msg.get(150)
                                == Some(&report.exec_type(self.options.client, &self.order.fills))
                                && (self.options.client != Version::Fix42
                                    || msg.get(20) == Some(report.action.transaction()))))
                }
            };
            let translated = matches!(wait, Wait::Client(report)
                if report.special == Special::BusinessReject)
                && msg.kind == "8"
                && msg.get(150) == Some("8");
            if matched || translated {
                return Taken::Match(msg);
            }
            if let Wait::Client(report) = wait
                && self.implied_new(report, &msg)
            {
                self.client_execs.extend(msg.get(17).map(str::to_owned));
                self.notes.push(format!(
                    "The OMS acknowledged the order itself before the fill: {}",
                    msg.summary()
                ));
                continue;
            }
            if leg == Leg::Client && msg.local_pending() {
                self.pending_seen = msg.get(11).map(str::to_owned);
                self.notes.push(format!(
                    "Extra pending report on the client leg: {}",
                    msg.summary()
                ));
                continue;
            }
            return Taken::Unexpected(format!(
                "Unexpected {} on the {} leg while waiting for {}.",
                msg.summary(),
                leg_name(leg),
                describe(wait, self.options, self.order.spec.multileg)
            ));
        }
        Taken::Empty
    }

    /// A venue can fill an order without an acknowledgement. An OMS can then report New first.
    fn implied_new(&self, report: &Report, msg: &Msg) -> bool {
        let mut past = self.steps.iter().take(self.step);
        past.all(|step| *step != Step::Venue(script::Reply::Ack))
            && self.client_execs.is_empty()
            && report.action.has_trade_values()
            && msg.kind == "8"
            && [(150, "0"), (39, "0"), (14, "0")]
                .iter()
                .all(|&(tag, value)| msg.get(tag) == Some(value))
            && msg.get(11) == Some(&report.client.0)
            && msg.get(17).is_some_and(|id| !id.is_empty())
    }

    /// The OMS told the client itself that this request is pending, so it need not relay the
    /// same state from the venue.
    fn knows_pending(&self, wait: &Wait) -> bool {
        let Wait::Client(report) = wait else {
            return false;
        };
        let exec_type = report.exec_type(self.options.client, &self.order.fills);
        self.own_pending
            && matches!(exec_type.as_str(), "6" | "E")
            && self.pending_seen.as_ref() == Some(&self.asked)
    }

    /// A pending report that reached the client before a venue reply was sent cannot relay that
    /// reply. It becomes a note, so a dropped relay times out instead of passing.
    fn settle_local_pending(&mut self) {
        let inbox = &mut self.inbox[Leg::Client.index()];
        let mut kept = VecDeque::with_capacity(inbox.len());
        while let Some(msg) = inbox.pop_front() {
            if msg.local_pending() {
                self.pending_seen = msg.get(11).map(str::to_owned);
                self.notes.push(format!(
                    "Extra pending report on the client leg: {}",
                    msg.summary()
                ));
            } else {
                kept.push_back(msg);
            }
        }
        *inbox = kept;
    }

    /// Fails on any message left after the last step, except an extra pending report.
    fn sweep(&mut self) -> Result<(), String> {
        for leg in [Leg::Client, Leg::Venue] {
            while let Some(msg) = self.inbox[leg.index()].pop_front() {
                if leg == Leg::Client && msg.local_pending() {
                    self.notes.push(format!(
                        "Extra pending report on the client leg: {}",
                        msg.summary()
                    ));
                } else if leg == Leg::Client
                    && let Some(result) = self.reaction(None, &msg)
                {
                    result?;
                } else if leg == Leg::Venue
                    && let Some(reason) = self.leaked(&msg)
                {
                    return Err(reason);
                } else {
                    return Err(format!(
                        "Unexpected {} on the {} leg after the last step.",
                        msg.summary(),
                        leg_name(leg)
                    ));
                }
            }
        }
        Ok(())
    }

    fn check(&mut self, wait: &Wait, msg: &Msg) -> Result<(), String> {
        match wait {
            Wait::Venue(request) => self.check_venue(*request, msg),
            Wait::Client(report) => self.check_client(report, msg),
            Wait::Refusal(_) => Ok(()),
        }
    }

    /// Compares one received message with the message that it relays.
    fn expect<'m>(&'m self, msg: &'m Msg, leg: Leg) -> Expect<'m> {
        let (version, sender) = match leg {
            Leg::Client => (self.options.client, self.options.venue),
            Leg::Venue => (self.options.venue, self.options.client),
        };
        Expect {
            msg,
            sent: &self.sent,
            version,
            sender,
            leg,
            rules: profile::rules_of(self.options, leg),
            judged: BTreeSet::new(),
            differences: Vec::new(),
        }
    }

    fn note(&mut self, differences: Vec<Difference>) {
        for new in differences {
            let known = self.differences.iter().any(|old| {
                (old.leg, &old.key, &old.received) == (new.leg, &new.key, &new.received)
            });
            if !known {
                self.differences.push(new);
            }
        }
    }

    #[allow(clippy::too_many_lines)] // One check after another, in tag order.
    fn check_venue(&mut self, request: Request, msg: &Msg) -> Result<(), String> {
        let mut fields = self.expect(msg, Leg::Venue);
        let id = msg.get(11).unwrap_or_default();
        if request != Request::Status && !(self.order.venue.fresh(id) && self.order.mass.1 != id) {
            return Err(format!(
                "The venue {} reuses or omits ClOrdID (11): {id:?}.",
                kind_name(&msg.kind)
            ));
        }
        fields.text(55, &self.order.symbol)?;
        if request == Request::MassCancel {
            fields.text(530, "1")?;
        } else {
            fields.text(54, &self.order.side)?;
        }
        if request == Request::Status {
            fields.text(11, &self.order.venue.current)?;
        }
        if !matches!(
            request,
            Request::New | Request::Status | Request::MassCancel
        ) {
            fields.text(41, &self.order.venue.current)?;
        }
        let (qty, price, stop_px) = self.order.terms(request);
        match request {
            Request::Status | Request::MassCancel => {}
            // The dictionary check reports a cancel without its quantity.
            Request::Cancel => fields.number_if_present(38, u128::from(qty) * SCALE)?,
            _ => {
                fields.number(38, u128::from(qty) * SCALE)?;
                fields.text(40, self.order.spec.ord_type)?;
                if self.order.has_limit_price() {
                    fields.number(44, price)?;
                }
                if let Some(stop) = stop_px {
                    fields.number(99, stop)?;
                }
                // An absent TimeInForce means Day.
                if self.order.spec.tif != "0" || msg.get(59).is_some() {
                    fields.text(59, self.order.spec.tif)?;
                }
                if let Some(date) = &self.order.expire_date {
                    fields.text(432, date)?;
                }
                if self.order.spec.multileg {
                    fields.legs()?;
                }
            }
        }
        let kind = venue_kind(request, self.order.spec.multileg);
        let version = self.options.client;
        let mut added = profile::tags_for(&self.options.instrument, version, kind);
        fields.instrument(&added)?;
        added.extend(profile::tags_for(&self.options.extra, version, kind));
        fields.finish(&added)?;
        let differences = fields.differences;
        self.note(differences);
        match request {
            Request::Status => {}
            Request::MassCancel => id.clone_into(&mut self.order.mass.1),
            Request::New => {
                self.order.venue.start(id);
                msg.get(55)
                    .unwrap_or(&self.order.symbol)
                    .to_owned()
                    .clone_into(&mut self.order.venue_symbol);
                // The OMS can state the contract in other fields than the client did.
                let sent = self.options.instrument.iter().map(|entry| entry.tag);
                let tags: BTreeSet<_> = sent
                    .chain(CONTRACT.into_iter().flatten().copied())
                    .collect();
                self.venue_instrument = tags
                    .into_iter()
                    .filter_map(|tag| Some(TagValue::new(tag, msg.get(tag)?)))
                    .collect();
            }
            Request::Cancel => {
                self.order.venue.propose(id);
                self.order.pending = Some(Pending::Cancel);
            }
            _ => {
                self.order.venue.propose(id);
                self.order.pending = Some(Pending::Replace {
                    qty,
                    price,
                    stop_px,
                });
            }
        }
        Ok(())
    }

    fn check_client(&mut self, report: &Report, msg: &Msg) -> Result<(), String> {
        let mut fields = self.expect(msg, Leg::Client);
        let translated = report.special == Special::BusinessReject && msg.kind == "8";
        self.check_state(&mut fields, report, translated)?;
        fields.finish(&profile::tags_for(
            &self.options.venue_extra,
            self.options.venue,
            report.kind(),
        ))?;
        let differences = fields.differences;
        self.note(differences);
        if translated {
            self.notes
                .push("The OMS turned the business reject into an order reject.".into());
        }
        if report.special != Special::None {
            return Ok(());
        }
        self.check_order_id(report, msg)?;
        if report.kind() == "8" {
            self.check_exec_id(report, msg)?;
        }
        Ok(())
    }

    /// The IDs, the order state and the order terms on one client message.
    #[allow(clippy::too_many_lines)] // One check after another, in tag order.
    fn check_state(
        &self,
        fields: &mut Expect<'_>,
        report: &Report,
        translated: bool,
    ) -> Result<(), String> {
        let version = self.options.client;
        let msg = fields.msg;
        let (id, orig) = &report.client;
        if translated {
            fields.text(11, id)?;
            fields.text(39, "8")?;
            fields.number(14, 0)?;
            return fields.number(151, 0);
        }
        if report.special == Special::BusinessReject {
            let expected_ref = if self.order.spec.multileg { "AB" } else { "D" };
            fields.text(372, expected_ref)?;
            fields.text(380, "0")?;
            if msg.get(379).is_some() {
                fields.text(379, id)?;
            }
            return Ok(());
        }
        if report.special == Special::MassCancelAck {
            fields.text(11, id)?;
            fields.text(530, "1")?;
            return fields.text(531, "1");
        }
        fields.text(11, id)?;
        if let Some(orig) = orig {
            fields.text(41, orig)?;
        }
        let status = report.ord_status(version);
        // Some systems report the fill that completes an order as Filled, also with a request open.
        let filled = report.leaves == 0 && matches!(status, "6" | "E") && msg.get(39) == Some("2");
        // The OMS can hold a second request that the venue does not know.
        let held = self.held_status().is_some() && self.held_status() == msg.get(39);
        if !filled && !held {
            fields.text(39, status)?;
        }
        if report.kind() == "9" {
            if msg.get(102).is_some() {
                fields.text(102, report.reject_reason)?;
            }
            return fields.text(434, report.response_to());
        }
        fields.text(55, &self.order.symbol)?;
        fields.text(54, &self.order.side)?;
        fields.number(14, u128::from(report.cum) * SCALE)?;
        fields.number(151, u128::from(report.leaves) * SCALE)?;
        fields.number(6, report.avg)?;
        fields.number_if_present(38, u128::from(report.qty) * SCALE)?;
        if self.order.has_limit_price() {
            fields.number_if_present(44, report.price)?;
        }
        if let Some(stop) = report.stop_px {
            fields.number_if_present(99, stop)?;
        }
        for (tag, expected) in [(40, self.order.spec.ord_type), (59, self.order.spec.tif)] {
            if msg.get(tag).is_some() {
                fields.text(tag, expected)?;
            }
        }
        let instrument = profile::tags_for(&self.options.instrument, version, "8");
        for (tag, value) in &instrument {
            if msg.get(*tag).is_some() {
                fields.text(*tag, value)?;
            }
        }
        // A report can leave the contract out.
        fields.contract(&instrument)?;
        if version == Version::Fix42 {
            fields.text(20, report.action.transaction())?;
        }
        if let Some((qty, price)) = report.last {
            fields.number(32, u128::from(qty) * SCALE)?;
            fields.number(31, price)?;
        }
        if let Some(index) = report.reference {
            let expected = self.order.fills[index]
                .client_exec
                .clone()
                .unwrap_or_default();
            fields.text(19, &expected)?;
        }
        Ok(())
    }

    /// An order keeps its OrderID (37). Only a replace can give it a new one.
    fn check_order_id(&mut self, report: &Report, msg: &Msg) -> Result<(), String> {
        let Some(id) = msg.get(37).filter(|id| *id != "NONE") else {
            return Ok(());
        };
        let rules = profile::rules_of(self.options, Leg::Client);
        let free = matches!(
            profile::rule(rules, self.options.client, &msg.kind, Key::Tag(37)),
            Some(Want::Any)
        );
        let old = self.client_order.replace(id.to_owned());
        let Some(old) = old.filter(|old| old != id && !free) else {
            return Ok(());
        };
        if report.action != Action::Replace {
            return Err(format!(
                "{} on the client leg: OrderID (37) changed from {old:?} to {id:?} for the same order.",
                kind_name(&msg.kind)
            ));
        }
        self.note(vec![Difference {
            leg: Leg::Client,
            field: "OrderID (37)".into(),
            key: "37".into(),
            sent: old,
            received: Some(id.to_owned()),
            msg: msg.clone(),
        }]);
        Ok(())
    }

    fn check_exec_id(&mut self, report: &Report, msg: &Msg) -> Result<(), String> {
        let exec = msg.get(17).unwrap_or_default();
        let allow_zero = report.action == Action::Status && exec == "0";
        if !allow_zero && (exec.is_empty() || self.client_execs.iter().any(|seen| seen == exec)) {
            return Err(format!(
                "The client report reuses or omits ExecID (17): {exec:?}. A repeated ExecID is a duplicate execution."
            ));
        }
        if !allow_zero {
            self.client_execs.push(exec.to_owned());
        }
        if report.action.has_trade_values()
            && report.reference.is_none()
            // The venue can be some fills ahead of the client.
            && let Some(fill) = self.order.fills.iter_mut().find(|f| f.client_exec.is_none())
        {
            fill.client_exec = Some(exec.to_owned());
        }
        Ok(())
    }
}

fn utc_date(utc_ms: u64) -> String {
    let mut buffer = [0; 21];
    let text = fix_codec::write_utc_timestamp(fix_codec::UtcMillis(utc_ms), &mut buffer);
    String::from_utf8_lossy(&text[..8]).into_owned()
}

enum Taken {
    Match(Msg),
    Unexpected(String),
    Empty,
}

/// Compares fields of one received message and names the first difference. A rule of the test
/// profile replaces the built-in comparison of its field.
struct Expect<'m> {
    msg: &'m Msg,
    /// The message that FIXTester sent on the other leg.
    sent: &'m [(u32, String)],
    version: Version,
    /// The FIX version of the other leg.
    sender: Version,
    leg: Leg,
    rules: &'m [Rule],
    judged: BTreeSet<Key>,
    differences: Vec<Difference>,
}

impl Expect<'_> {
    fn name(&self, key: Key) -> String {
        match key {
            Key::Tag(tag) => format!(
                "{} ({tag})",
                self.version
                    .dictionary()
                    .field(tag)
                    .map_or("field", |field| field.name)
            ),
            Key::Customer => "Customer (109 or 448)".into(),
            Key::Trader => "Trader (448)".into(),
        }
    }

    fn differs(&self, key: Key, actual: Option<&str>, expected: &str) -> String {
        format!(
            "{} on the {} leg: {} is {}, expected {expected}.",
            kind_name(&self.msg.kind),
            leg_name(self.leg),
            self.name(key),
            shown(actual),
        )
    }

    /// Applies the profile's rule for one field. `None` means that there is no rule.
    fn ruled(
        &self,
        key: Key,
        actual: Option<&str>,
        original: Option<&str>,
    ) -> Option<Result<(), String>> {
        let want = profile::rule(self.rules, self.version, &self.msg.kind, key)?;
        let equal = |expected: &str| {
            actual.is_some_and(|value| {
                value == expected
                    || matches!(key, Key::Tag(6 | 38 | 44 | 99))
                        && parse_qty(value).is_some_and(|v| Some(v) == parse_qty(expected))
            })
        };
        let (holds, expected) = match want {
            Want::Any => (true, ""),
            Want::Present => (actual.is_some(), "a value"),
            Want::Dropped => (actual.is_none(), "no field"),
            Want::Value(value) => (equal(value), value.as_str()),
            // The suite sent nothing to keep.
            Want::Same => original.map_or((true, ""), |value| (equal(value), value)),
        };
        Some(if holds {
            Ok(())
        } else {
            Err(self.differs(key, actual, expected))
        })
    }

    fn compare(
        &mut self,
        tag: u32,
        expected: &str,
        equal: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        let key = Key::Tag(tag);
        self.judged.insert(key);
        let actual = self.msg.get(tag);
        if let Some(result) = self.ruled(key, actual, Some(expected)) {
            result
        } else if actual.is_some_and(equal) {
            Ok(())
        } else {
            Err(self.differs(key, actual, expected))
        }
    }

    fn text(&mut self, tag: u32, expected: &str) -> Result<(), String> {
        self.compare(tag, expected, |actual| actual == expected)
    }

    fn number(&mut self, tag: u32, expected: u128) -> Result<(), String> {
        self.compare(tag, &format_qty(expected), |actual| {
            parse_qty(actual) == Some(expected)
        })
    }

    fn number_if_present(&mut self, tag: u32, expected: u128) -> Result<(), String> {
        if self.msg.get(tag).is_some() {
            self.number(tag, expected)
        } else {
            Ok(())
        }
    }

    /// Each leg keeps its place and each of its fields.
    fn legs(&self) -> Result<(), String> {
        let sent = legs(self.sent);
        let received = legs(&self.msg.fields);
        if sent.len() != received.len() {
            return Err(self.differs(
                Key::Tag(555),
                Some(&received.len().to_string()),
                &sent.len().to_string(),
            ));
        }
        for (number, (sent, received)) in sent.into_iter().zip(received).enumerate() {
            // The last leg runs to the end of the message.
            let kind = &self.msg.kind;
            for (tag, value) in sent
                .iter()
                .filter(|(t, _)| leg_field(self.version, kind, *t))
            {
                let actual = received.iter().find(|(t, _)| t == tag);
                let actual = actual.map(|(_, v)| v.as_str());
                let key = Key::Tag(*tag);
                let same = actual.is_some_and(|a| {
                    a == value || parse_qty(a).is_some_and(|v| Some(v) == parse_qty(value))
                });
                let result = self.ruled(key, actual, Some(value)).unwrap_or_else(|| {
                    if same {
                        Ok(())
                    } else {
                        Err(self.differs(key, actual, value))
                    }
                });
                result.map_err(|reason| format!("Leg {}. {reason}", number + 1))?;
            }
        }
        Ok(())
    }

    /// Checks what no fixed check covered: the added tags, the parties, the reject text and time,
    /// and the profile's other rules. Without a rule, a change here is only a note.
    fn finish(&mut self, added: &[(u32, String)]) -> Result<(), String> {
        let mut open: BTreeSet<Key> = added.iter().map(|(tag, _)| Key::Tag(*tag)).collect();
        open.extend([Key::Customer, Key::Trader]);
        if self.leg == Leg::Client {
            open.extend([58, 60, 102].map(Key::Tag));
        }
        let rules = self.rules.iter();
        let set_by_profile = rules
            .filter(|r| profile::rule(self.rules, self.version, &self.msg.kind, r.key).is_some());
        open.extend(set_by_profile.map(|rule| rule.key));
        for key in open {
            // Leg fields repeat, and `check_order_id` handles OrderID.
            let kind = &self.msg.kind;
            let on_leg = matches!(key, Key::Tag(tag) if leg_field(self.version, kind, tag));
            if self.judged.contains(&key) || on_leg {
                continue;
            }
            let sent = value_of(self.sent, key);
            let actual = value_of(&self.msg.fields, key);
            if let Some(result) = self.ruled(key, actual, sent) {
                result?;
                continue;
            }
            let Some(sent) = sent else {
                continue;
            };
            // The message had a place for the field on the other leg, and has none here.
            if actual.is_none()
                && !profile::states(self.version, kind, key, sent)
                && profile::states(self.sender, kind, key, sent)
            {
                continue;
            }
            let kept = match (key, actual) {
                (Key::Tag(60), Some(actual)) => same_time(actual, sent),
                // The dictionary check reports a missing time where the message needs one.
                (Key::Tag(60), None) => true,
                // The words of a reject are free. Losing them is not.
                (Key::Tag(58), actual) => actual.is_some(),
                (_, actual) => actual == Some(sent),
            };
            if !kept {
                self.differ(key, sent.to_owned(), actual.map(str::to_owned));
            }
        }
        Ok(())
    }

    fn differ(&mut self, key: Key, sent: String, received: Option<String>) {
        self.differences.push(Difference {
            leg: self.leg,
            field: self.name(key),
            key: match key {
                Key::Tag(tag) => tag.to_string(),
                Key::Customer => "customer".into(),
                Key::Trader => "trader".into(),
            },
            sent,
            received,
            msg: self.msg.clone(),
        });
    }

    /// The instrument at the venue. A tag that tells one derivative from another must be there,
    /// if the venue's FIX version can write it. Any other identifier is a difference if it is
    /// missing, which [`Self::finish`] finds.
    fn instrument(&mut self, tags: &[(u32, String)]) -> Result<(), String> {
        for (tag, value) in tags {
            let needed = matches!(tag, 167 | 200 | 201 | 202 | 205 | 541)
                && profile::writable(self.version, &self.msg.kind, *tag, value);
            if needed || self.msg.get(*tag).is_some() {
                self.text(*tag, value)?;
            }
        }
        for (forms, lost) in self.contract(tags)? {
            let kind = &self.msg.kind;
            let carried = |tag: &&u32| profile::carries(self.version, kind, Key::Tag(**tag));
            let Some(tag) = forms.iter().find(carried) else {
                continue;
            };
            let key = Key::Tag(*tag);
            let actual = self.msg.get(*tag);
            match profile::rule(self.rules, self.version, kind, key) {
                None => self.differ(key, lost, actual.map(str::to_owned)),
                Some(Want::Same) => return Err(self.differs(key, actual, &lost)),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// FIX versions write the same fact about a derivative in different fields. Compares each
    /// field that states such a fact with `sent`, also if `sent` states it in another field.
    /// Returns the facts that the FIX version can only write in another field, and that the
    /// message does not state.
    fn contract(&self, sent: &[(u32, String)]) -> Result<Vec<(&'static [u32], String)>, String> {
        let kind = &self.msg.kind;
        // `(same)` asks for this comparison. Another rule replaces it.
        let decided = |tag: u32| {
            let want = profile::rule(self.rules, self.version, kind, Key::Tag(tag));
            want.is_some_and(|want| *want != Want::Same)
        };
        let mut lost = Vec::new();
        for forms in CONTRACT {
            let stated: Vec<_> = forms
                .iter()
                .filter_map(|tag| Some((*tag, contract_fact(*tag, forms, sent)?)))
                .collect();
            let Some((_, first)) = stated.first() else {
                continue;
            };
            let mut found = false;
            for tag in forms {
                let Some(actual) = contract_fact(*tag, forms, &self.msg.fields) else {
                    continue;
                };
                found = true;
                // A rule on the month leaves the day under test.
                let from = if *tag == 205 && decided(200) { 6 } else { 0 };
                let same = |(_, fact): &(u32, String)| fact.get(from..) == actual.get(from..);
                if !decided(*tag) && !stated.iter().any(same) {
                    return Err(self.differs(Key::Tag(*tag), self.msg.get(*tag), first));
                }
            }
            let writable = |(tag, _): &(u32, String)| {
                value_of(sent, Key::Tag(*tag))
                    .is_some_and(|value| profile::writable(self.version, kind, *tag, value))
            };
            if !found && first != OTHER_SECURITY && !stated.iter().any(writable) {
                lost.push((forms, first.clone()));
            }
        }
        // FIX 4.2 has no MaturityDate. Its month must be right even if the day is lost.
        if let Some(month) = value_of(sent, Key::Tag(541)).and_then(|date| date.get(..6))
            && value_of(sent, Key::Tag(200)).is_none()
            && !profile::carries(self.version, kind, Key::Tag(541))
            && let Some(actual) = self.msg.get(200)
            && actual != month
            && !decided(200)
        {
            return Err(self.differs(Key::Tag(200), Some(actual), month));
        }
        Ok(lost)
    }
}

/// The fields that state one fact: the kind of security, a call or a put, and the last day.
const CONTRACT: [&[u32]; 3] = [&[461, 167], &[461, 201], &[541, 205]];
const OTHER_SECURITY: &str = "another security type";

/// What `tag` says about the fact of these `forms`. CFICode (461) starts with the category and,
/// for an option, C or P.
fn contract_fact(tag: u32, forms: &[u32], fields: &[(u32, String)]) -> Option<String> {
    let value = value_of(fields, Key::Tag(tag))?;
    let fact = match tag {
        541 => return Some(value.to_owned()),
        205 => {
            let month = value_of(fields, Key::Tag(200))?;
            return Some(format!("{month}{value:0>2}"));
        }
        167 => match value {
            "OPT" => "an option",
            "FUT" => "a future",
            _ => OTHER_SECURITY,
        },
        201 if value == "1" => "a call",
        201 => "a put",
        _ if forms.contains(&201) => match value.get(..2)? {
            "OC" => "a call",
            "OP" => "a put",
            _ => return None,
        },
        _ => match value.get(..1)? {
            "O" => "an option",
            "F" => "a future",
            _ => OTHER_SECURITY,
        },
    };
    Some(fact.to_owned())
}

/// PartyRole (452) of the customer and of the trader who sent the order.
const CUSTOMER_ROLE: &str = "3";
const TRADER_ROLE: &str = "11";

fn shown(value: Option<&str>) -> String {
    value.map_or_else(|| "missing".to_owned(), |v| format!("{v:?}"))
}

fn set(fields: &mut Vec<(u32, String)>, tag: u32, value: String) {
    if let Some(field) = fields.iter_mut().find(|(t, _)| *t == tag) {
        field.1 = value;
    } else {
        fields.push((tag, value));
    }
}

pub(crate) fn value_of(fields: &[(u32, String)], key: Key) -> Option<&str> {
    let tag = |wanted: u32| {
        fields
            .iter()
            .find(|(tag, _)| *tag == wanted)
            .map(|(_, value)| value.as_str())
    };
    // PartyRole follows the PartyID that it describes.
    let party = |role: &str| {
        let mut id = None;
        fields.iter().find_map(|(tag, value)| match tag {
            448 => {
                id = Some(value.as_str());
                None
            }
            452 if value == role => id,
            _ => None,
        })
    };
    match key {
        Key::Tag(number) => tag(number),
        Key::Customer => tag(109).or_else(|| party(CUSTOMER_ROLE)),
        Key::Trader => party(TRADER_ROLE),
    }
}

/// The part of each leg from its symbol (600) up to the next one.
pub(crate) fn legs(fields: &[(u32, String)]) -> Vec<&[(u32, String)]> {
    let starts = fields.iter().enumerate();
    let starts: Vec<_> = starts
        .filter(|(_, (t, _))| *t == 600)
        .map(|(i, _)| i)
        .collect();
    let ends = starts.iter().skip(1).copied().chain([fields.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&a, b)| &fields[a..b])
        .collect()
}

/// Compares two UTC timestamps to the precision that both have. FIX 4.2 systems often omit
/// milliseconds.
pub(crate) fn same_time(a: &str, b: &str) -> bool {
    let len = a.len().min(b.len());
    len >= 17 && a.get(..len) == b.get(..len)
}

fn venue_kind(request: Request, multileg: bool) -> &'static str {
    match request {
        Request::New if multileg => "AB",
        Request::New => "D",
        Request::Cancel => "F",
        Request::ReplaceQty
        | Request::ReplaceQtyDown
        | Request::ReplaceQtyToCum
        | Request::ReplaceQtyBelowCum
        | Request::ReplacePrice
        | Request::ReplacePriceAndQty
            if multileg =>
        {
            "AC"
        }
        Request::ReplaceQty
        | Request::ReplaceQtyDown
        | Request::ReplaceQtyToCum
        | Request::ReplaceQtyBelowCum
        | Request::ReplacePrice
        | Request::ReplacePriceAndQty => "G",
        Request::Status => "H",
        Request::MassCancel => "q",
    }
}

fn kind_name(kind: &str) -> &'static str {
    match kind {
        "D" => "NewOrderSingle",
        "F" => "OrderCancelRequest",
        "G" => "OrderCancelReplaceRequest",
        "H" => "OrderStatusRequest",
        "q" => "OrderMassCancelRequest",
        "r" => "OrderMassCancelReport",
        "j" => "BusinessMessageReject",
        "AB" => "NewOrderMultileg",
        "AC" => "MultilegOrderCancelReplace",
        "8" => "ExecutionReport",
        "9" => "OrderCancelReject",
        "3" => "Reject",
        _ => "Message",
    }
}

fn leg_name(leg: Leg) -> &'static str {
    match leg {
        Leg::Client => "client",
        Leg::Venue => "venue",
    }
}

fn describe(wait: &Wait, options: &Options, multileg: bool) -> String {
    match wait {
        Wait::Venue(request) => {
            format!(
                "{} on the venue leg",
                kind_name(venue_kind(*request, multileg))
            )
        }
        Wait::Refusal(_) => "the refusal of a faulty request".into(),
        Wait::Client(report) if report.kind() == "9" => {
            "OrderCancelReject on the client leg".into()
        }
        Wait::Client(report) if report.kind() == "j" => {
            "BusinessMessageReject on the client leg".into()
        }
        Wait::Client(report) if report.kind() == "r" => {
            "OrderMassCancelReport on the client leg".into()
        }
        Wait::Client(report) => format!(
            "ExecutionReport {} (150={} 39={}) on the client leg",
            report.action.label(),
            report.exec_type(options.client, &[]),
            report.ord_status(options.client)
        ),
    }
}
