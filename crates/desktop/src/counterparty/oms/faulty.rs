//! The steps where FIXTester is a faulty client or a faulty venue, and what an OMS can lawfully
//! do about each one. The next correct step of a script proves that the order state survived.
use super::order::{Order, Report, SCALE, Special};
use super::profile::{self, TagValue};
use super::script::{Bad, Odd, Part, Reply, Request};
use super::{
    Action, Difference, Expect, Leg, Msg, Out, Run, SETTLE_MS, Scenario, Version, Wait, format_qty,
    kind_name, parse_qty, set, shown, venue_kind,
};
use std::fmt::Write as _;

const POSS_RESEND: (u32, &str) = (97, "Y");

/// Leaves out a value of the OMS that FIXTester cannot send back, for example a ClOrdID that is
/// missing or not printable. The OrderID still names the order.
pub(super) fn can_send(mut fields: Vec<(u32, String)>) -> Vec<(u32, String)> {
    fields.retain(|(_, value)| crate::model::sendable(value));
    fields
}

/// What a script knows about the faulty messages that it sent.
#[derive(Debug, Clone, Default)]
pub(super) struct Faulty {
    /// FIXTester closes the orders that a failed script leaves open.
    pub closes: bool,
    pub closed: bool,
    /// The script got as far as its first faulty message.
    pub sent: bool,
    /// The last new order, for a copy with PossResend.
    pub last_new: Vec<(u32, String)>,
    /// The last fill, for a copy with the same ExecID.
    pub last_fill: Vec<(u32, String)>,
    odd: Vec<OddSent>,
    /// The ExecID of each correct venue report that is no bust or correction.
    pub correct: Vec<String>,
    /// The last state of the order before the current one.
    old_state: Option<Report>,
    /// A second request that the OMS holds while the first one is open.
    pub held: Option<Box<BadRequest>>,
    /// The answer to the held request, if it came early.
    early: Vec<Msg>,
    /// The kind of the last request that the OMS refused.
    refused: Option<&'static str>,
    /// Each new order that the venue received.
    pub at_venue: Vec<Msg>,
    /// The venue ClOrdIDs of orders that are closed or that a check accepted.
    done: Vec<String>,
    /// Which lawful reactions happened.
    pub said: Vec<String>,
}

/// A request that must get a refusal.
#[derive(Debug, Clone)]
pub(super) struct BadRequest {
    bad: Bad,
    kind: &'static str,
    fields: Vec<(u32, String)>,
    id: String,
    orig: String,
    /// The OrdStatus with and without the open request when FIXTester sent this one.
    statuses: [&'static str; 2],
    /// The OMS left the request to the venue, which refused it.
    forwarded: bool,
    /// The OMS did not answer it while another request was open.
    held: bool,
}

/// A report that the client need not get.
#[derive(Debug, Clone)]
struct OddSent {
    odd: Odd,
    exec: Option<String>,
    /// The true state of the order after it.
    report: Report,
    /// The cancel ID, if a client cancel closed the order. FIX does not say which ID a later
    /// report has.
    cancel: Option<String>,
    /// The wrong CumQty, LeavesQty and AvgPx, if the venue sent them.
    wrong: Option<[u128; 3]>,
    relayed: bool,
}

/// What an ExecutionReport says, in either FIX version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Meaning {
    Trade,
    Bust,
    Correct,
    /// Only the state of the order.
    State,
}

fn meaning(version: Version, msg: &Msg) -> Meaning {
    let exec_type = msg.get(150).unwrap_or_default();
    if version == Version::Fix42 {
        return match msg.get(20) {
            Some("1") => Meaning::Bust,
            Some("2") => Meaning::Correct,
            Some("3") => Meaning::State,
            _ if matches!(exec_type, "1" | "2") => Meaning::Trade,
            _ => Meaning::State,
        };
    }
    match exec_type {
        "F" | "1" | "2" => Meaning::Trade,
        "H" => Meaning::Bust,
        "G" => Meaning::Correct,
        _ => Meaning::State,
    }
}

fn number(msg: &Msg, tag: u32) -> Option<u128> {
    msg.get(tag).and_then(parse_qty)
}

/// An OrdStatus of an order that cannot trade any more.
fn is_closed(status: &str) -> bool {
    matches!(status, "2" | "3" | "4" | "8" | "C")
}

impl Faulty {
    pub fn new(scenario: Scenario) -> Self {
        Self {
            closes: scenario.is_faulty(),
            ..Self::default()
        }
    }
}

impl Bad {
    fn what(self) -> String {
        match self {
            Self::SameId => "order with the used ClOrdID".into(),
            Self::ZeroQty => "order with quantity 0".into(),
            Self::NoSide => "order without a side".into(),
            Self::OrdType => "order with 40=Z".into(),
            Self::OffTick => "order off the tick".into(),
            Self::OffLot => "order off the lot".into(),
            Self::Instrument => "order for this instrument".into(),
            Self::Unknown(request) => {
                format!(
                    "{} of an unknown order",
                    kind_name(venue_kind(request, false))
                )
            }
            Self::State(request) => kind_name(venue_kind(request, false)).into(),
        }
    }

    /// Only the OMS can know a used ClOrdID, and it must not send an invalid message itself. A
    /// venue can judge the tick, the lot and the state of an order as well as the OMS can.
    fn is_strict(self) -> bool {
        !matches!(
            self,
            Self::OffTick | Self::OffLot | Self::Unknown(_) | Self::State(_)
        )
    }
}

impl Odd {
    /// The trade is real, so the client can get it.
    fn is_trade(self) -> bool {
        matches!(self, Self::Trade(_) | Self::WrongTotals(_))
    }

    fn what(self) -> &'static str {
        match self {
            Self::Repeat { .. } => "the repeated fill",
            Self::Trade(_) | Self::WrongTotals(_) => "the trade",
            Self::Undo => "the bust",
            Self::LateAck => "the late acknowledgement",
            Self::UnknownOrder => "the fill of an unknown order",
            Self::UnknownCancelReject => "the reject of an unknown cancel",
            Self::BustUnknown => "the bust of an unknown execution",
            Self::CorrectUnknown => "the correction of an unknown execution",
            Self::BustAgain => "the second bust",
            Self::CorrectBusted => "the correction of a busted fill",
            Self::OrderCopy => "the PossResend copy",
        }
    }
}

/// The steps that send a faulty message.
impl Run<'_> {
    /// A new order with PossResend. `known` sends the last order again.
    pub(super) fn resend_new(&mut self, known: bool, now: u64) -> Out {
        let mut out = if known {
            let report = self.state_report();
            self.faulty.odd.push(OddSent {
                odd: Odd::OrderCopy,
                exec: None,
                report,
                cancel: None,
                wrong: None,
                relayed: false,
            });
            Out {
                leg: Leg::Client,
                kind: "D",
                fields: self.faulty.last_new.clone(),
            }
        } else {
            self.request(Request::New, now)
        };
        let (tag, value) = POSS_RESEND;
        out.fields.insert(0, (tag, value.into()));
        out
    }

    /// The next order of the script. It has half the quantity, so a copy of the first order
    /// cannot pass for it.
    pub(super) fn start_fresh(&mut self) {
        self.faulty.old_state = Some(self.state_report());
        self.faulty.done.append(&mut self.order.venue.used);
        let old = &self.order;
        let mut order = Order::new(
            self.options,
            old.price,
            old.spec,
            old.expire_date.clone(),
            format!("{}2", old.id),
        );
        order.qty = self.options.qty / 2;
        self.order = order;
    }

    pub(super) fn bad_request(&mut self, bad: Bad, now: u64) -> (Out, Box<BadRequest>) {
        let client = self.order.client.clone();
        let unknown = format!("{}-{}-UNKNOWN", self.options.prefix, self.index);
        let mut out = match bad {
            Bad::Unknown(request) => {
                unknown.clone_into(&mut self.order.client.current);
                self.request(request, now)
            }
            Bad::State(request) => self.request(request, now),
            _ => self.request(Request::New, now),
        };
        self.order.client = client;
        self.spoil(bad, &mut out.fields);
        if bad == Bad::SameId {
            set(&mut out.fields, 11, self.order.client.current.clone());
        }
        self.sent.clone_from(&out.fields);
        let of = |tag| super::value_of(&out.fields, super::Key::Tag(tag)).unwrap_or_default();
        let request = BadRequest {
            bad,
            kind: out.kind,
            id: of(11).to_owned(),
            orig: of(41).to_owned(),
            statuses: [self.order.status(), self.order.base()],
            fields: out.fields.clone(),
            forwarded: false,
            held: false,
        };
        (out, Box::new(request))
    }

    fn spoil(&self, bad: Bad, fields: &mut Vec<(u32, String)>) {
        let options = self.options;
        match bad {
            // Other terms, so the OMS cannot take it for the same order.
            Bad::SameId => set(fields, 38, (self.order.qty / 2).to_string()),
            Bad::ZeroQty => set(fields, 38, "0".into()),
            Bad::NoSide => fields.retain(|(tag, _)| *tag != 54),
            Bad::OrdType => set(fields, 40, "Z".into()),
            Bad::OffTick => set(fields, 44, format_qty(self.order.price + options.tick / 2)),
            Bad::OffLot => {
                let half = u128::from(options.lot) * SCALE / 2;
                let qty = u128::from(self.order.qty) * SCALE + half;
                set(fields, 38, format_qty(qty));
            }
            Bad::Instrument => {
                let normal = &options.instrument;
                fields.retain(|(tag, _)| !normal.iter().any(|entry| entry.tag == *tag));
                if let Some((symbol, tags)) = &options.faulty_instrument {
                    set(fields, 55, symbol.clone());
                    for (tag, value) in profile::tags_for(tags, options.client, "D") {
                        set(fields, tag, value);
                    }
                }
            }
            Bad::Unknown(_) | Bad::State(_) => {}
        }
    }

    /// The state of the order now, without a change to it.
    fn state_report(&self) -> Report {
        self.order.clone().apply(Reply::StatusReport)
    }

    #[allow(clippy::too_many_lines)] // One flat arm for each faulty report.
    pub(super) fn odd_report(&mut self, odd: Odd, now: u64) -> Out {
        let exec_id = self.next_id("E");
        let time = self.time(now);
        let version = self.options.venue;
        let unknown = format!("{}-{}-UNKNOWN", self.options.prefix, self.index);
        let mut wrong = None;
        // A report that has no effect keeps the state of the order.
        let idle = |action, last, reference| Report {
            action,
            last,
            reference,
            ..self.state_report()
        };
        let last_fill = self.order.fills.len().checked_sub(1);
        let (report, mut fields) = match odd {
            // `resend_new` sends it.
            Odd::OrderCopy => (self.state_report(), Vec::new()),
            Odd::Repeat { resend } => {
                let mut fields = self.faulty.last_fill.clone();
                if resend {
                    let (tag, value) = POSS_RESEND;
                    fields.insert(0, (tag, value.into()));
                }
                (self.state_report(), fields)
            }
            Odd::Trade(part) | Odd::WrongTotals(part) => {
                let report = self.order.apply(Reply::Fill(part));
                if let Some(fill) = self.order.fills.last_mut() {
                    exec_id.clone_into(&mut fill.venue_exec);
                }
                let mut fields = self.order.venue_report(&report, version, &exec_id, &time);
                if matches!(odd, Odd::WrongTotals(_)) {
                    let extra = u128::from(self.order.qty / 10) * SCALE;
                    let totals = [
                        u128::from(report.cum) * SCALE + extra,
                        u128::from(report.leaves) * SCALE + extra,
                        report.avg * 2,
                    ];
                    for (tag, value) in [14, 151, 6].into_iter().zip(totals) {
                        set(&mut fields, tag, format_qty(value));
                    }
                    wrong = Some(totals);
                }
                (report, fields)
            }
            Odd::Undo => {
                let report = self.order.apply(Reply::Bust);
                let fields = self.order.venue_report(&report, version, &exec_id, &time);
                (report, fields)
            }
            Odd::LateAck => {
                let current = self.state_report();
                let stale = Report {
                    action: Action::Acknowledge,
                    status: "0",
                    cum: 0,
                    leaves: current.qty,
                    avg: 0,
                    ..current.clone()
                };
                let fields = self.order.venue_report(&stale, version, &exec_id, &time);
                (current, fields)
            }
            Odd::UnknownOrder => {
                let mut other = self.order.clone();
                other.id.push('X');
                other.venue.start(&unknown);
                let report = other.apply(Reply::Fill(Part::Tenths(4)));
                let fields = other.venue_report(&report, version, &exec_id, &time);
                (self.state_report(), fields)
            }
            Odd::UnknownCancelReject => {
                let fields = vec![
                    (37, "NONE".into()),
                    (11, format!("{unknown}-C")),
                    (41, unknown.clone()),
                    (39, "8".into()),
                    (434, "1".into()),
                    (102, "1".into()),
                    (58, "FIXTester venue rejects an unknown cancel".into()),
                ];
                (self.state_report(), fields)
            }
            Odd::BustUnknown | Odd::BustAgain => {
                let reference = last_fill.filter(|_| odd == Odd::BustAgain);
                let report = idle(Action::Bust, None, reference);
                let fields = self.order.venue_report(&report, version, &exec_id, &time);
                (report, fields)
            }
            Odd::CorrectUnknown | Odd::CorrectBusted => {
                let reference = last_fill.filter(|_| odd == Odd::CorrectBusted);
                let price = self.order.price + self.options.tick;
                let last = Some((self.order.qty * 2 / 10, price));
                let report = idle(Action::Correct, last, reference);
                let fields = self.order.venue_report(&report, version, &exec_id, &time);
                (report, fields)
            }
        };
        if matches!(odd, Odd::BustUnknown | Odd::CorrectUnknown) {
            fields.push((19, unknown));
        }
        let kind = if odd == Odd::UnknownCancelReject {
            "9"
        } else {
            "8"
        };
        if !matches!(odd, Odd::Repeat { .. }) {
            self.append_venue_extra(kind, &mut fields);
        }
        let fields = can_send(fields);
        self.sent.clone_from(&fields);
        let cancel = self.order.client.used.last();
        let cancel = cancel.filter(|id| is_closed(report.status) && **id != report.client.0);
        self.faulty.odd.push(OddSent {
            odd,
            exec: super::value_of(&fields, super::Key::Tag(17)).map(str::to_owned),
            cancel: cancel.cloned(),
            report,
            wrong,
            relayed: false,
        });
        Out {
            leg: Leg::Venue,
            kind,
            fields,
        }
    }
}

/// The refusal of a faulty request.
impl Run<'_> {
    /// Reads what the OMS did with the request. Returns false when the script must wait.
    pub(super) fn poll_refusal(
        &mut self,
        mut request: Box<BadRequest>,
        deadline: u64,
        now: u64,
        out: &mut Vec<Out>,
    ) -> bool {
        // An OMS that refuses the request and also sends it must fail, so look at the venue first.
        if let Some(msg) = self.inbox[Leg::Venue.index()].pop_front() {
            match self.forwarded(&mut request, &msg, now) {
                Ok(Some(mut reply)) => {
                    self.append_venue_extra(reply.kind, &mut reply.fields);
                    self.sent.clone_from(&reply.fields);
                    out.push(reply);
                    self.waiting = Some((Wait::Refusal(request), now + self.options.reply_ms));
                }
                // The script ended without a verdict on this request.
                Ok(None) => {}
                Err(reason) => self.fail(now, reason),
            }
            return true;
        }
        while let Some(msg) = self.inbox[Leg::Client.index()].pop_front() {
            match self.refusal(&request, &msg) {
                Some(Ok(text)) => {
                    self.faulty.said.push(text);
                    self.faulty.refused = Some(request.kind);
                    return true;
                }
                Some(Err(reason)) => {
                    self.fail(now, reason);
                    return true;
                }
                None if msg.local_pending() => self.notes.push(format!(
                    "Extra pending report on the client leg: {}",
                    msg.summary()
                )),
                None => {
                    let what = request.bad.what();
                    let text = msg.summary();
                    self.fail(
                        now,
                        format!("Unexpected {text} on the client leg while waiting for the refusal of the {what}."),
                    );
                    return true;
                }
            }
        }
        if now < deadline {
            self.waiting = Some((Wait::Refusal(request), deadline));
            return false;
        }
        let what = request.bad.what();
        if matches!(request.bad, Bad::State(_))
            && !request.forwarded
            && matches!(self.order.status(), "6" | "E")
            && !request.held
        {
            request.held = true;
            self.faulty.held = Some(request);
        } else if self.options.people_ms.is_some() && request.kind != "D" && !request.forwarded {
            self.decline(now, format!("No answer to the {what} before the person's deadline. A person answers it in the OMS, so this is not a fault."));
        } else {
            self.fail(
                now,
                format!(
                    "No answer to the {what} within {} ms. The client cannot know what happened to it.",
                    self.options.reply_ms
                ),
            );
        }
        true
    }

    /// When the script waits for a refusal, this is the time that it waits.
    pub(super) fn refusal_deadline(&self, request: &BadRequest, now: u64) -> u64 {
        match self.options.people_ms {
            Some(ms) if request.kind != "D" => now + ms,
            _ => now + self.options.reply_ms,
        }
    }

    /// The OMS sent the request to the venue. Returns the venue's reject.
    #[allow(clippy::too_many_lines)] // One check after another.
    fn forwarded(
        &mut self,
        request: &mut BadRequest,
        msg: &Msg,
        now: u64,
    ) -> Result<Option<Out>, String> {
        let what = request.bad.what();
        if !matches!(msg.kind.as_str(), "D" | "F" | "G") {
            return Err(format!(
                "Unexpected {} on the venue leg while waiting for the refusal of the {what}.",
                msg.summary()
            ));
        }
        if request.forwarded {
            return Err(format!(
                "The OMS sent the {what} to the venue again: {}.",
                msg.summary()
            ));
        }
        let strict = self.options.oms_refuses.unwrap_or(request.bad.is_strict());
        if strict {
            return Err(format!(
                "The OMS must refuse the {what}, but the venue received {}.",
                msg.summary()
            ));
        }
        if msg.kind == "F" && request.kind == "G" {
            self.decline(
                now,
                "The OMS turned the replace into a cancel, so the venue steps did not run.".into(),
            );
            return Ok(None);
        }
        if msg.kind != request.kind {
            return Err(format!("The OMS turned the {what} into {}.", msg.summary()));
        }
        request.forwarded = true;
        let fresh = msg.get(11).unwrap_or_default().to_owned();
        if let Bad::State(state) = request.bad {
            let qty = super::value_of(&request.fields, super::Key::Tag(38)).unwrap_or_default();
            return self
                .forwarded_state(state, request.held, qty, msg)
                .map(Some);
        }
        if !self.order.venue.fresh(&fresh) {
            return Err(format!(
                "The venue {} reuses or omits ClOrdID (11): {fresh:?}.",
                kind_name(&msg.kind)
            ));
        }
        let mut fields = self.expect(msg, Leg::Venue);
        for tag in [54, 55, 40, 59] {
            match super::value_of(&request.fields, super::Key::Tag(tag)) {
                Some(value) if tag != 59 || msg.get(59).is_some() => fields.text(tag, value)?,
                None if msg.get(tag).is_some() && tag == 54 => {
                    return Err(format!(
                        "The OMS chose a side for the {what}: {}.",
                        shown(msg.get(54))
                    ));
                }
                _ => {}
            }
        }
        for tag in [38, 44] {
            let sent = super::value_of(&request.fields, super::Key::Tag(tag)).and_then(parse_qty);
            match sent {
                // The dictionary check reports a cancel without its quantity.
                Some(value) if msg.kind == "F" => fields.number_if_present(tag, value)?,
                Some(value) => fields.number(tag, value)?,
                None => {}
            }
        }
        // An order that fails a check stays open, so `close_orders` rejects it.
        self.order.venue.used.push(fresh.clone());
        if msg.kind == "D" {
            return Ok(Some(self.venue_order_reject(msg, now)));
        }
        Ok(Some(Out {
            leg: Leg::Venue,
            kind: "9",
            fields: can_send(vec![
                (37, "NONE".into()),
                (11, fresh),
                (41, msg.get(41).unwrap_or("NONE").to_owned()),
                (39, "8".into()),
                (434, if msg.kind == "F" { "1" } else { "2" }.into()),
                (102, "1".into()),
                (58, "FIXTester venue does not know the order".into()),
            ]),
        }))
    }

    /// The venue refuses a cancel or a replace of the script's own order.
    fn forwarded_state(
        &mut self,
        request: Request,
        held: bool,
        sent_qty: &str,
        msg: &Msg,
    ) -> Result<Out, String> {
        let saved = (
            sent_qty.to_owned(),
            self.order.client.clone(),
            self.order.venue.clone(),
            self.order.pending,
        );
        // An OMS can limit the new quantity to CumQty.
        let limited = request == Request::ReplaceQtyBelowCum
            && number(msg, 38) == Some(u128::from(self.order.cum) * SCALE);
        let as_request = if limited {
            Request::ReplaceQtyToCum
        } else {
            request
        };
        let mut msg = msg.clone();
        if held && msg.kind == "F" && msg.get(38) == Some(&saved.0) {
            // The quantity at the time of the cancel. The first request changed it since.
            set(&mut msg.fields, 38, self.order.qty.to_string());
        }
        let msg = &msg;
        self.check_venue(as_request, msg)?;
        if limited {
            self.faulty
                .said
                .push("The OMS raised the new quantity to CumQty.".into());
        }
        let used = std::mem::take(&mut self.order.venue.used);
        (_, self.order.client, self.order.venue, self.order.pending) = saved;
        self.order.venue.used = used;
        let status = self.order.status();
        let reason = if matches!(status, "6" | "E") {
            "3"
        } else if is_closed(status) {
            "0"
        } else {
            "2"
        };
        let report = Report {
            action: if msg.kind == "F" {
                Action::RejectCancel
            } else {
                Action::RejectReplace
            },
            reject_reason: reason,
            venue: (
                msg.get(11).unwrap_or_default().to_owned(),
                Some(self.order.venue.current.clone()),
            ),
            ..self.state_report()
        };
        Ok(Out {
            leg: Leg::Venue,
            kind: "9",
            fields: can_send(self.order.venue_report(&report, self.options.venue, "", "")),
        })
    }

    /// A reject of a new order that the venue does not want.
    fn venue_order_reject(&mut self, order: &Msg, now: u64) -> Out {
        let exec_id = self.next_id("E");
        let copy = |tag: u32| Some((tag, order.get(tag)?.to_owned()));
        let mut fields = vec![
            (37, format!("{exec_id}-V")),
            (11, order.get(11).unwrap_or_default().to_owned()),
            (17, exec_id),
            (150, "8".into()),
            (39, "8".into()),
        ];
        fields.extend(copy(55));
        fields.push((54, order.get(54).unwrap_or(&self.order.side).to_owned()));
        fields.extend(copy(38));
        fields.extend([(14, "0"), (151, "0"), (6, "0")].map(|(t, v)| (t, v.to_owned())));
        if self.options.venue == Version::Fix42 {
            fields.extend([(20, "0"), (32, "0"), (31, "0")].map(|(t, v)| (t, v.to_owned())));
        }
        fields.extend([
            (58, "FIXTester venue rejects the order".to_owned()),
            (60, self.time(now)),
        ]);
        Out {
            leg: Leg::Venue,
            kind: "8",
            fields: can_send(fields),
        }
    }

    /// The message answers this request.
    fn answers(request: &BadRequest, msg: &Msg) -> bool {
        match msg.kind.as_str() {
            "3" => msg.get(372).is_none_or(|kind| kind == request.kind),
            "j" => match msg.get(379) {
                Some(id) => id == request.id,
                None => msg.get(372) == Some(request.kind),
            },
            "8" => msg.get(11) == Some(&request.id) && !msg.local_pending(),
            "9" => msg.get(11) == Some(&request.id),
            _ => false,
        }
    }

    /// Checks the answer to a faulty request. `None` means that the message is no answer.
    fn refusal(&mut self, request: &BadRequest, msg: &Msg) -> Option<Result<String, String>> {
        if !Self::answers(request, msg) {
            return None;
        }
        let what = request.bad.what();
        let name = kind_name(&msg.kind);
        let kind = msg.kind.as_str();
        let checked = match kind {
            "8" if msg.get(150) != Some("8") => Err(format!(
                "The OMS did not refuse the {what}: {}.",
                msg.summary()
            )),
            "8" if request.kind != "D" => Err(format!(
                "The OMS answered the {what} with a reject of the order ({}). An OrderCancelReject (35=9) is the answer.",
                msg.summary()
            )),
            "9" if request.kind == "D" => Err(format!(
                "The OMS answered the {what} with {}.",
                msg.summary()
            )),
            "8" => self.check_order_refusal(request, msg),
            "9" => self.check_cancel_refusal(request, msg),
            _ => Ok(()),
        };
        Some(checked.map(|()| {
            let mut text = if request.forwarded {
                format!("The OMS left the {what} to the venue and relayed the reject")
            } else {
                format!("The OMS refused the {what}")
            };
            let _ = write!(text, " with {name} (35={kind})");
            for tag in [102, 103, 373, 380] {
                if let Some(value) = msg.get(tag) {
                    let _ = write!(text, " {tag}={value}");
                }
            }
            if let Some(words) = msg.get(58) {
                let _ = write!(text, ": {words}");
            }
            text.push('.');
            text
        }))
    }

    fn check_order_refusal(&mut self, request: &BadRequest, msg: &Msg) -> Result<(), String> {
        self.new_exec_id(msg)?;
        // The ID also names the first order, so its own state is right as well.
        let state = self.state_report();
        if request.bad == Bad::SameId && Self::has_state(msg, &state) {
            return Ok(());
        }
        let mut fields = self.expect(msg, Leg::Client);
        fields.text(39, "8")?;
        fields.number(14, 0)?;
        fields.number(151, 0)?;
        let differences = self.relayed_tags(request, fields)?;
        self.note(differences);
        Ok(())
    }

    /// The relay of a reject keeps what the venue said.
    fn relayed_tags(
        &self,
        request: &BadRequest,
        mut fields: Expect,
    ) -> Result<Vec<Difference>, String> {
        if request.forwarded {
            let (tags, kind) = (&self.options.venue_extra, &fields.msg.kind);
            fields.finish(&profile::tags_for(tags, self.options.venue, kind))?;
        }
        Ok(fields.differences)
    }

    fn check_cancel_refusal(&mut self, request: &BadRequest, msg: &Msg) -> Result<(), String> {
        let statuses = [self.order.status(), self.order.base()];
        let actual = msg.get(39).unwrap_or_default();
        let right = match request.bad {
            // FIX asks for Rejected (8) here. Any closed status tells the client the same.
            Bad::Unknown(_) => is_closed(actual),
            // The OMS can answer before or after it reads the next venue report.
            _ => statuses.contains(&actual) || request.statuses.contains(&actual),
        };
        let mut fields = self.expect(msg, Leg::Client);
        // A replace that ended in the meantime gave the order another ID.
        if msg.get(41) != Some(&self.order.client.current) || !request.held {
            fields.text(41, &request.orig)?;
        }
        if !right {
            let expected = if matches!(request.bad, Bad::Unknown(_)) {
                "8"
            } else {
                statuses[0]
            };
            fields.text(39, expected)?;
        }
        fields.text(434, if request.kind == "F" { "1" } else { "2" })?;
        if !request.forwarded {
            return Ok(());
        }
        if msg.get(102).is_some()
            && let Some(reason) = super::value_of(&self.sent, super::Key::Tag(102))
        {
            fields.text(102, reason)?;
        }
        let differences = self.relayed_tags(request, fields)?;
        self.note(differences);
        // The reject of an order can have a placeholder in place of its OrderID.
        if matches!(request.bad, Bad::State(_)) && self.order.base() != "8" {
            self.check_order_id(&self.state_report(), msg)?;
        }
        Ok(())
    }

    fn new_exec_id(&mut self, msg: &Msg) -> Result<(), String> {
        let exec = msg.get(17).unwrap_or_default();
        if exec.is_empty() || self.client_execs.iter().any(|seen| seen == exec) {
            return Err(format!(
                "The client report reuses or omits ExecID (17): {exec:?}. A repeated ExecID is a duplicate execution."
            ));
        }
        self.client_execs.push(exec.to_owned());
        Ok(())
    }

    fn has_state(msg: &Msg, state: &Report) -> bool {
        msg.get(39) == Some(state.status)
            && number(msg, 14) == Some(u128::from(state.cum) * SCALE)
            && number(msg, 151) == Some(u128::from(state.leaves) * SCALE)
            && number(msg, 6) == Some(state.avg)
    }

    /// Keeps the answer to a held request that comes while the script waits for something else.
    pub(super) fn keeps_early(&mut self, msg: &Msg) -> bool {
        let early = self
            .faulty
            .held
            .as_deref()
            .is_some_and(|request| Self::answers(request, msg));
        if early {
            self.faulty.early.push(msg.clone());
        }
        early
    }

    /// The held request must get its answer now.
    pub(super) fn answer_held(&mut self, now: u64) {
        if let Some(request) = self.faulty.held.take() {
            for msg in std::mem::take(&mut self.faulty.early).into_iter().rev() {
                self.inbox[Leg::Client.index()].push_front(msg);
            }
            let deadline = self.refusal_deadline(&request, now);
            self.waiting = Some((Wait::Refusal(request), deadline));
        }
    }

    /// The OrdStatus of a request that the OMS holds, which the venue does not know.
    pub(super) fn held_status(&self) -> Option<&'static str> {
        let request = self.faulty.held.as_deref()?;
        Some(if request.kind == "F" { "6" } else { "E" })
    }
}

/// The reaction to a faulty venue report.
impl Run<'_> {
    /// An OMS can tell the venue that it does not accept a faulty report, or the bust of one.
    pub(super) fn told_the_venue(&mut self, leg: Leg, msg: &Msg) -> bool {
        let id = msg.get(if msg.kind == "Q" { 17 } else { 379 });
        let is = |exec: &String| id == Some(exec);
        // The client sent the copy of an order.
        let odd = |sent: &&OddSent| sent.odd != Odd::OrderCopy;
        let mut faulty = self.faulty.odd.iter().filter(odd).peekable();
        let told = leg == Leg::Venue
            && self.faulty.closes
            && matches!(msg.kind.as_str(), "Q" | "j" | "3")
            && faulty.peek().is_some()
            && (faulty.any(|sent| sent.exec.as_ref().is_some_and(is))
                || !self.faulty.correct.iter().any(is));
        if told {
            if id.is_none() {
                self.notes.push(format!(
                    "The OMS did not say which venue report it refuses: {}",
                    msg.summary()
                ));
            }
            let kind = match msg.kind.as_str() {
                "Q" => "DontKnowTrade",
                "3" => "Reject",
                _ => kind_name(&msg.kind),
            };
            self.faulty.said.push(format!(
                "The OMS answered the venue with {kind} (35={}).",
                msg.kind
            ));
        }
        told
    }

    /// The message is the relay that the script waits for, and not a reaction to an odd report.
    fn is_awaited(&self, report: &Report, msg: &Msg) -> bool {
        msg.kind == report.kind()
            && (report.special != Special::None
                || msg.get(11) == Some(&report.client.0)
                    && (msg.kind != "8"
                        || (self.options.client != Version::Fix42
                            || msg.get(20) == Some(report.action.transaction()))
                            && msg.get(150)
                                == Some(&report.exec_type(self.options.client, &self.order.fills))
                            && report.last.is_none_or(|(qty, _)| {
                                number(msg, 32) == Some(u128::from(qty) * SCALE)
                            })))
    }

    /// Judges a client message that an odd report can explain. `None` means that it cannot.
    pub(super) fn reaction(
        &mut self,
        awaited: Option<&Report>,
        msg: &Msg,
    ) -> Option<Result<(), String>> {
        if self.faulty.odd.is_empty()
            || msg.local_pending()
            || awaited.is_some_and(|report| self.is_awaited(report, msg))
        {
            return None;
        }
        let sent = self.faulty.odd.last()?.clone();
        match msg.kind.as_str() {
            "9" if sent.odd == Odd::UnknownCancelReject => {
                return Some(Err(format!(
                    "The client received {} for a cancel that it did not send.",
                    msg.summary()
                )));
            }
            "j" | "3" if sent.odd == Odd::OrderCopy => {
                self.faulty.said.push(format!(
                    "The OMS refused the PossResend copy with {} (35={}).",
                    kind_name(&msg.kind),
                    msg.kind
                ));
                return Some(Ok(()));
            }
            "8" => {}
            _ => return None,
        }
        // An old ExecID is no new execution. The client can recognize it.
        let exec = msg.get(17).unwrap_or_default();
        if !exec.is_empty() && self.client_execs.iter().any(|seen| seen == exec) {
            if matches!(sent.odd, Odd::Repeat { .. } | Odd::OrderCopy) {
                self.faulty.said.push(
                    "The OMS repeated the report to the client with its first ExecID.".into(),
                );
                return Some(Ok(()));
            }
            return None;
        }
        let version = self.options.client;
        let result = match meaning(version, msg) {
            Meaning::Trade => self.relayed_trade(msg),
            Meaning::Bust if sent.odd == Odd::Undo => self.relayed_bust(msg),
            Meaning::Bust | Meaning::Correct => Err(format!(
                "The client received {} as a new report: {}.",
                sent.odd.what(),
                msg.summary()
            )),
            Meaning::State => self.reported_state(&sent, msg),
        };
        Some(result.and_then(|()| {
            // A status report can have ExecID 0.
            if exec == "0" && meaning(version, msg) == Meaning::State {
                return Ok(());
            }
            self.new_exec_id(msg)
        }))
    }

    /// The first real trade of an odd report that the client did not get yet, and that this is.
    fn relayed_trade(&mut self, msg: &Msg) -> Result<(), String> {
        let qty = number(msg, 32);
        let found = self.faulty.odd.iter().position(|sent| {
            sent.odd.is_trade()
                && !sent.relayed
                && sent.report.last.map(|(qty, _)| u128::from(qty) * SCALE) == qty
        });
        let Some(at) = found else {
            let what = self.faulty.odd.last().map_or("a report", |s| s.odd.what());
            return Err(format!(
                "The client received {what} as a new execution: {}.",
                msg.summary()
            ));
        };
        let sent = self.faulty.odd[at].clone();
        let mut fields = self.expect(msg, Leg::Client);
        if sent.cancel.is_none() || msg.get(11) != sent.cancel.as_deref() {
            fields.text(11, &sent.report.client.0)?;
        }
        fields.text(54, &self.order.side)?;
        if let Some((_, price)) = sent.report.last {
            fields.number(31, price)?;
        }
        let status = msg.get(39).unwrap_or_default();
        // A late fill does not open a closed order.
        if !(is_closed(sent.report.status) && is_closed(status)) {
            fields.text(39, sent.report.status)?;
        }
        let totals = [14, 151, 6].map(|tag| number(msg, tag));
        if sent.wrong.is_some_and(|wrong| totals == wrong.map(Some)) {
            self.notes.push(
                "The OMS passed the wrong CumQty, LeavesQty and AvgPx of the venue on to the client."
                    .into(),
            );
        } else {
            fields.number(14, u128::from(sent.report.cum) * SCALE)?;
            fields.number(151, u128::from(sent.report.leaves) * SCALE)?;
            fields.number(6, sent.report.avg)?;
        }
        self.faulty.odd[at].relayed = true;
        if let Some(fill) = self.order_fill(at) {
            fill.client_exec = msg.get(17).map(str::to_owned);
        }
        self.faulty
            .said
            .push("The OMS passed the trade on to the client.".into());
        Ok(())
    }

    /// The fill of an odd trade, if the order still is the current one.
    fn order_fill(&mut self, at: usize) -> Option<&mut super::order::Fill> {
        let same = self.faulty.odd[at].report.client.0 == self.order.client.current;
        self.order.fills.last_mut().filter(|_| same)
    }

    fn relayed_bust(&mut self, msg: &Msg) -> Result<(), String> {
        let bust = self.faulty.odd.last().map(|sent| sent.report.clone());
        let trade = self
            .faulty
            .odd
            .iter()
            .any(|s| s.odd.is_trade() && s.relayed);
        let expected = self.order.fills.last().and_then(|f| f.client_exec.clone());
        let (Some(report), true, Some(expected)) = (bust, trade, expected) else {
            return Err(format!(
                "The client received the bust of a trade that it did not get: {}.",
                msg.summary()
            ));
        };
        let mut fields = self.expect(msg, Leg::Client);
        fields.text(11, &report.client.0)?;
        fields.text(19, &expected)?;
        fields.text(39, report.status)?;
        fields.number(14, u128::from(report.cum) * SCALE)?;
        fields.number(151, u128::from(report.leaves) * SCALE)?;
        fields.number(6, report.avg)?;
        if let Some(sent) = self.faulty.odd.last_mut() {
            sent.relayed = true;
        }
        Ok(())
    }

    /// The OMS can report the state of the order at any time, if it is the true state.
    fn reported_state(&mut self, sent: &OddSent, msg: &Msg) -> Result<(), String> {
        let report = &sent.report;
        let refused = msg.get(150) == Some("8");
        if refused && sent.odd == Odd::OrderCopy && msg.get(11) == Some(&report.client.0) {
            self.notes.push(format!(
                "The OMS rejected the PossResend copy as a duplicate. A client can read it as a reject of its open order: {}",
                msg.summary()
            ));
            return Ok(());
        }
        let what = sent.odd.what();
        let exec_type = msg.get(150).unwrap_or_default();
        if matches!(exec_type, "3" | "4" | "5" | "8" | "C") && msg.get(39) != Some(exec_type) {
            return Err(format!(
                "After {what}, the client received a report that contradicts itself: {}.",
                msg.summary()
            ));
        }
        // The OMS can send the state later, or read the copy of an order after the next fill.
        let later = [Some(self.state_report()), self.faulty.old_state.clone()];
        let is_right = later.iter().flatten().any(|state| {
            state.client.0 == report.client.0
                && msg.get(11) == Some(&state.client.0)
                && Self::has_state(msg, state)
        });
        if is_right {
            return self.right_state(what);
        }
        let mut fields = self.expect(msg, Leg::Client);
        let result = fields
            .text(11, &report.client.0)
            .and_then(|()| fields.text(39, report.status))
            .and_then(|()| fields.number(14, u128::from(report.cum) * SCALE))
            .and_then(|()| fields.number(151, u128::from(report.leaves) * SCALE))
            .and_then(|()| fields.number(6, report.avg));
        result.map_err(|reason| format!("After {what}: {reason}"))?;
        self.right_state(what)
    }

    #[allow(clippy::unnecessary_wraps)] // The last step of a check.
    fn right_state(&mut self, what: &str) -> Result<(), String> {
        self.faulty
            .said
            .push(format!("After {what}, the OMS reported the right state."));
        Ok(())
    }

    /// The second copy of an order that the OMS already has.
    pub(super) fn sent_copy(&self, msg: &Msg) -> Option<String> {
        let mut sent = self.faulty.odd.iter();
        let qty = sent.find(|s| s.odd == Odd::OrderCopy)?.report.qty;
        (matches!(msg.kind.as_str(), "D" | "AB")
            && number(msg, 38) == Some(u128::from(qty) * SCALE))
        .then(|| {
            format!(
                "The OMS sent the PossResend order to the venue a second time: {}.",
                msg.summary()
            )
        })
    }

    /// Why a request on the venue leg after the last step is wrong, if the OMS refused it before.
    pub(super) fn leaked(&self, msg: &Msg) -> Option<String> {
        self.sent_copy(msg).or_else(|| {
            (self.faulty.refused == Some(msg.kind.as_str())).then(|| {
                format!(
                    "The OMS refused a request, but the venue received {}.",
                    msg.summary()
                )
            })
        })
    }

    /// Runs once after the last step. A failed script closes its orders and waits for the OMS.
    pub(super) fn finish_faulty(&mut self, now: u64, out: &mut Vec<Out>) {
        if self.faulty.closed {
            return;
        }
        self.faulty.closed = true;
        if self.failure.is_none() && self.declined.is_none() {
            self.judge_missing_reports();
        }
        if self.failure.is_some() || self.declined.is_some() {
            self.close_orders(now, out);
            if !out.is_empty() {
                self.end = Some(now + SETTLE_MS);
            }
        }
    }

    fn judge_missing_reports(&mut self) {
        let relayed = |odd: fn(Odd) -> bool| {
            let mut sent = self.faulty.odd.iter();
            sent.find(|s| odd(s.odd)).map(|s| s.relayed)
        };
        let trade = relayed(Odd::is_trade);
        let undo = relayed(|odd| odd == Odd::Undo);
        if trade == Some(true) && undo == Some(false) {
            self.failure =
                Some("The client got the trade, but not the bust that takes it back.".into());
        } else if trade == Some(false) {
            self.notes.push(
                "The OMS did not pass a real trade on to the client. Check that it tells a person."
                    .into(),
            );
        } else if let Some(sent) = self.faulty.odd.last()
            && self.faulty.said.is_empty()
        {
            let what = sent.odd.what();
            self.faulty.said.push(format!(
                "The OMS ignored {what}, and the order state stayed right."
            ));
        }
    }

    /// Cancels the open order of the script and rejects each other order that the venue got.
    fn close_orders(&mut self, now: u64, out: &mut Vec<Out>) {
        if !self.order.venue.current.is_empty() && !is_closed(self.order.base()) {
            let report = self.order.apply(Reply::UnsolicitedCancel);
            out.push(self.venue_out(&report, now));
        }
        let orders = std::mem::take(&mut self.faulty.at_venue);
        for order in orders {
            let id = order.get(11).unwrap_or_default().to_owned();
            let known = self.order.venue.used.contains(&id) || self.faulty.done.contains(&id);
            // An order without a ClOrdID is never the one that is already closed.
            if known && !id.is_empty() {
                continue;
            }
            self.faulty.done.push(id);
            let mut reject = self.venue_order_reject(&order, now);
            self.append_venue_extra(reject.kind, &mut reject.fields);
            out.push(reject);
        }
    }
}

/// The instrument of a faulty order: its symbol and its other tags.
pub(super) type Instrument = (String, Vec<TagValue>);
