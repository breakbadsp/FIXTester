//! OMS regression suite for a DMA OMS. FIXTester is the client on the OMS inbound leg and the
//! venue on its outbound leg. Each scenario drives one order and checks that the OMS forwards
//! each client request and relays each venue reply exactly once with the same order state.
mod drive;
mod order;
mod script;
#[cfg(test)]
mod tests;

pub use drive::{Config, Line, Outcome, ScenarioResult, SuiteReport};
pub(crate) use drive::{Legs, run_suite};
pub use script::{Entry, Scenario};

use crate::model::execution::{Action, format_qty, parse_qty};
use fix_dict::Version;
use order::{Order, Pending, Report, SCALE, Special};
use script::{Request, Step};
use serde::Serialize;
use std::collections::VecDeque;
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
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut decoder = fix_codec::Decoder::new(crate::model::FIELDS_MAX);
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

/// The order terms and timing for one suite run.
#[derive(Debug, Clone)]
pub struct Options {
    pub symbol: String,
    pub side: String,
    pub qty: u64,
    pub price: String,
    pub extra: Vec<(u32, String)>,
    pub reply_ms: u64,
    pub client: Version,
    pub venue: Version,
    /// Makes ClOrdID, OrderID, and ExecID values unique across runs.
    pub prefix: String,
    pub utc_ms: u64,
}

impl Options {
    pub fn check(&self) -> crate::Result<u128> {
        let fail = |text: &str| Err(crate::invalid(text));
        if self.symbol.trim().is_empty() {
            return fail("Enter a symbol.");
        }
        if !matches!(self.side.as_str(), "1" | "2") {
            return fail("Choose Buy (1) or Sell (2).");
        }
        if self.qty < 10 || !self.qty.is_multiple_of(10) {
            return fail(
                "Enter a quantity that is a multiple of 10. Expected AvgPx values then have exact decimals.",
            );
        }
        if self.reply_ms == 0 {
            return fail("Enter a reply deadline above 0 ms.");
        }
        if let Some((tag, _)) = self.extra.iter().find(|(tag, _)| MANAGED.contains(tag)) {
            return Err(crate::invalid(format!(
                "Remove tag {tag}. The suite sets it on each request."
            )));
        }
        match parse_qty(&self.price) {
            Some(price) if price > 0 => Ok(price),
            _ => fail("Enter a limit price above 0 with at most 6 decimals."),
        }
    }
}

#[derive(Debug)]
enum Wait {
    Venue(Request),
    Client(Box<Report>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub pass: bool,
    /// The OMS refused a request itself, so the venue steps never ran.
    pub declined: bool,
    pub reason: String,
    pub notes: Vec<String>,
}

/// One scenario as a pure state machine. The caller owns the sockets and the clock.
#[derive(Debug)]
pub struct Run<'a> {
    options: &'a Options,
    steps: &'static [Step],
    index: usize,
    order: Order,
    step: usize,
    waiting: Option<(Wait, u64)>,
    inbox: [VecDeque<Msg>; 2],
    failure: Option<String>,
    notes: Vec<String>,
    end: Option<u64>,
    serial: u32,
    client_execs: Vec<String>,
    /// The ClOrdID of the last client request.
    asked: String,
    declined: Option<String>,
}

impl<'a> Run<'a> {
    /// `options` must pass [`Options::check`].
    pub fn new(options: &'a Options, scenario: Scenario, index: usize) -> Self {
        let price = parse_qty(&options.price).unwrap_or(SCALE);
        let spec = scenario.spec();
        let expire_date = (spec.tif == "6").then(|| utc_date(options.utc_ms));
        let order = Order::new(
            options.symbol.trim(),
            &options.side,
            options.qty,
            price,
            spec,
            expire_date,
            format!("{}-{index}-V", options.prefix),
        );
        Self {
            options,
            steps: scenario.steps(),
            index,
            order,
            step: 0,
            waiting: None,
            inbox: [VecDeque::new(), VecDeque::new()],
            failure: None,
            notes: Vec::new(),
            end: None,
            serial: 0,
            client_execs: Vec::new(),
            asked: String::new(),
            declined: None,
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
        self.inbox[leg.index()].push_back(msg);
    }

    pub fn done(&self, now: u64) -> bool {
        self.end.is_some_and(|end| now >= end)
    }

    pub fn verdict(&self) -> Verdict {
        Verdict {
            pass: self.failure.is_none() && self.declined.is_none(),
            declined: self.failure.is_none() && self.declined.is_some(),
            reason: self
                .failure
                .clone()
                .or_else(|| self.declined.clone())
                .unwrap_or_else(|| "Each request and reply was relayed once.".into()),
            notes: self.notes.clone(),
        }
    }

    /// Advance the scenario. Call after each received message and at least every few ms.
    #[allow(clippy::too_many_lines)] // One flat arm for each state.
    pub fn poll(&mut self, now: u64) -> Vec<Out> {
        let mut out = Vec::new();
        loop {
            if self.end.is_some() {
                if self.failure.is_none()
                    && let Err(reason) = self.sweep()
                {
                    self.failure = Some(reason);
                }
                return out;
            }
            if let Some((wait, deadline)) = self.waiting.take() {
                match self.take(&wait) {
                    Taken::Match(msg) => {
                        if let Err(reason) = self.check(&wait, &msg) {
                            self.fail(now, reason);
                        }
                    }
                    Taken::Unexpected(reason) => self.fail(now, reason),
                    Taken::Empty if self.own_answer(&wait, now) => {}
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
                        return out;
                    }
                }
                continue;
            }
            let Some(&step) = self.steps.get(self.step) else {
                self.end = Some(now + SETTLE_MS);
                continue;
            };
            self.step += 1;
            let deadline = now + self.options.reply_ms;
            match step {
                Step::Client(request) => {
                    out.push(self.request(request, now));
                    self.waiting = Some((Wait::Venue(request), deadline));
                }
                Step::Venue(reply) => {
                    self.settle_local_pending();
                    let report = self.order.apply(reply);
                    let exec_id = self.next_id("E");
                    if report.action.has_trade_values()
                        && report.reference.is_none()
                        && let Some(fill) = self.order.fills.last_mut()
                    {
                        exec_id.clone_into(&mut fill.venue_exec);
                    }
                    out.push(Out {
                        leg: Leg::Venue,
                        kind: report.kind(),
                        fields: self.order.venue_report(
                            &report,
                            self.options.venue,
                            &exec_id,
                            &self.time(now),
                        ),
                    });
                    self.waiting = Some((Wait::Client(Box::new(report)), deadline));
                }
            }
        }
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
            // The venue's scripted status reply has no request to answer.
            self.step += 1;
            if let Err(reason) = self.check_client(&report, &msg) {
                self.fail(now, reason);
            }
            return true;
        }
        let refusal = inbox.iter().position(|m| match m.kind.as_str() {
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
        self.declined = Some(format!(
            "The OMS refused the {} itself, so the venue steps did not run: {} {}",
            kind_name(venue_kind(*request, self.order.spec.multileg)),
            msg.summary(),
            msg.get(58).unwrap_or("(no text)")
        ));
        self.end = Some(now + SETTLE_MS);
        true
    }

    fn fail(&mut self, now: u64, reason: String) {
        self.failure = Some(reason);
        self.waiting = None;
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
            self.order.client.start(&id);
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
        }
        fields
    }

    fn append_extra(&self, kind: &'static str, fields: &mut Vec<(u32, String)>) {
        let dict = self.options.client.dictionary();
        let defines = |tag: u32| {
            dict.field(tag).is_none()
                || dict
                    .message(kind)
                    .is_some_and(|message| message.body.contains(tag))
        };
        for (tag, value) in self.options.extra.iter().filter(|(tag, _)| defines(*tag)) {
            if let Some(field) = fields.iter_mut().find(|(t, _)| t == tag) {
                field.1.clone_from(value);
            } else {
                fields.push((*tag, value.clone()));
            }
        }
    }

    fn take(&mut self, wait: &Wait) -> Taken {
        let leg = match wait {
            Wait::Venue(_) => Leg::Venue,
            Wait::Client(_) => Leg::Client,
        };
        while let Some(msg) = self.inbox[leg.index()].pop_front() {
            let matched = match wait {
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
        !self.steps[..self.step].contains(&Step::Venue(script::Reply::Ack))
            && self.client_execs.is_empty()
            && report.action.has_trade_values()
            && msg.kind == "8"
            && [(150, "0"), (39, "0"), (14, "0")]
                .iter()
                .all(|&(tag, value)| msg.get(tag) == Some(value))
            && msg.get(11) == Some(&report.client.0)
            && msg.get(17).is_some_and(|id| !id.is_empty())
    }

    /// A pending report that reached the client before a venue reply was sent cannot relay that
    /// reply. It becomes a note, so a dropped relay times out instead of passing.
    fn settle_local_pending(&mut self) {
        let inbox = &mut self.inbox[Leg::Client.index()];
        let mut kept = VecDeque::with_capacity(inbox.len());
        while let Some(msg) = inbox.pop_front() {
            if msg.local_pending() {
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
        }
    }

    fn check_venue(&mut self, request: Request, msg: &Msg) -> Result<(), String> {
        let version = self.options.venue;
        let mut fields = Expect::new(msg, version, "venue");
        if request == Request::MassCancel {
            let id = msg.get(11).unwrap_or_default();
            if !self.order.venue.fresh(id) {
                return Err(format!(
                    "The venue {} reuses or omits ClOrdID (11): {id:?}.",
                    kind_name(&msg.kind)
                ));
            }
            fields.text(530, "1")?;
            fields.text(55, &self.order.symbol)?;
            self.order.venue.start(id);
            return Ok(());
        }
        fields.text(55, &self.order.symbol)?;
        fields.text(54, &self.order.side)?;
        if request == Request::Status {
            return fields.text(11, &self.order.venue.current);
        }
        let id = msg.get(11).unwrap_or_default();
        if !self.order.venue.fresh(id) {
            return Err(format!(
                "The venue {} reuses or omits ClOrdID (11): {id:?}.",
                kind_name(&msg.kind)
            ));
        }
        if request == Request::Cancel {
            fields.text(41, &self.order.venue.current)?;
            self.order.venue.propose(id);
            self.order.pending = Some(Pending::Cancel);
            return Ok(());
        }
        let (qty, price, stop_px) = self.order.terms(request);
        fields.number(38, u128::from(qty) * SCALE)?;
        fields.text(40, self.order.spec.ord_type)?;
        if self.order.has_limit_price() {
            fields.number(44, price)?;
        }
        if let Some(stop) = stop_px {
            fields.number(99, stop)?;
        }
        if self.order.spec.tif != "0" {
            fields.text(59, self.order.spec.tif)?;
        }
        if let Some(date) = &self.order.expire_date {
            fields.text(432, date)?;
        }
        if self.order.spec.multileg {
            fields.text(555, "2")?;
        }
        if request == Request::New {
            self.order.venue.start(id);
        } else {
            fields.text(41, &self.order.venue.current)?;
            self.order.venue.propose(id);
            self.order.pending = Some(Pending::Replace {
                qty,
                price,
                stop_px,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // One rule after another.
    fn check_client(&mut self, report: &Report, msg: &Msg) -> Result<(), String> {
        let version = self.options.client;
        let mut fields = Expect::new(msg, version, "client");
        let (id, orig) = &report.client;
        if report.special == Special::BusinessReject && msg.kind == "8" {
            self.notes
                .push("The OMS turned the business reject into an order reject.".into());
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
        if !filled {
            fields.text(39, status)?;
        }
        if report.kind() == "9" {
            return fields.text(434, report.response_to());
        }
        fields.text(55, &self.order.symbol)?;
        fields.text(54, &self.order.side)?;
        fields.number(14, u128::from(report.cum) * SCALE)?;
        fields.number(151, u128::from(report.leaves) * SCALE)?;
        fields.number(6, report.avg)?;
        if msg.get(38).is_some() {
            fields.number(38, u128::from(report.qty) * SCALE)?;
        }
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
            && let Some(fill) = self.order.fills.last_mut()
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

/// Compares fields of one received message and names the first difference.
struct Expect<'m> {
    msg: &'m Msg,
    version: Version,
    leg: &'static str,
}

impl<'m> Expect<'m> {
    fn new(msg: &'m Msg, version: Version, leg: &'static str) -> Self {
        Self { msg, version, leg }
    }

    fn name(&self, tag: u32) -> &'static str {
        self.version
            .dictionary()
            .field(tag)
            .map_or("field", |field| field.name)
    }

    fn differs(&self, tag: u32, actual: Option<&str>, expected: &str) -> String {
        format!(
            "{} on the {} leg: {} ({tag}) is {}, expected {expected}.",
            kind_name(&self.msg.kind),
            self.leg,
            self.name(tag),
            actual.map_or_else(|| "missing".to_owned(), |v| format!("{v:?}")),
        )
    }

    fn text(&mut self, tag: u32, expected: &str) -> Result<(), String> {
        let actual = self.msg.get(tag);
        if actual == Some(expected) {
            Ok(())
        } else {
            Err(self.differs(tag, actual, expected))
        }
    }

    fn number(&mut self, tag: u32, expected: u128) -> Result<(), String> {
        let actual = self.msg.get(tag);
        if actual.and_then(parse_qty) == Some(expected) {
            Ok(())
        } else {
            Err(self.differs(tag, actual, &format_qty(expected)))
        }
    }
}

fn venue_kind(request: Request, multileg: bool) -> &'static str {
    match request {
        Request::New if multileg => "AB",
        Request::New => "D",
        Request::Cancel => "F",
        Request::ReplaceQty
        | Request::ReplaceQtyDown
        | Request::ReplaceQtyToCum
        | Request::ReplacePrice
        | Request::ReplacePriceAndQty
            if multileg =>
        {
            "AC"
        }
        Request::ReplaceQty
        | Request::ReplaceQtyDown
        | Request::ReplaceQtyToCum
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
