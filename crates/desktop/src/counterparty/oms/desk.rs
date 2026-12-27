//! The part of the fake OMS that keeps its own order book: it refuses faulty requests, and it
//! does not trust the venue. A [`Slip`] removes one guard. A [`Style`] is another lawful way.
use super::super::{Leg, Msg, Out, Version, format_qty, parse_qty};
use super::{get, remove, set};
use std::collections::HashMap;

const ONE: u128 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slip {
    None,
    /// Forwards the faulty order.
    TakesOrder,
    /// Refuses the faulty order and forwards it as well.
    RefusesAndTakesOrder,
    /// Gives no answer to a faulty order.
    IgnoresOrder,
    /// Acknowledges the faulty order itself.
    AcksOrder,
    /// Answers a faulty order with a used ExecID.
    UsedExecId,
    /// Rejects the order with the wrong LeavesQty.
    RejectsWithLeaves,
    /// Rounds the price and the quantity, and fills in a missing side.
    RepairsOrder,
    TakesCopy,
    IgnoresResentNew,
    /// Gives no answer to a cancel or a replace that it cannot carry out.
    IgnoresRequest,
    RefusesAndTakesRequest,
    /// Answers a cancel or a replace with a reject of the order.
    RejectsOrderForRequest,
    WrongRequestStatus,
    WrongRequestId,
    WrongResponseTo,
    /// Keeps the terms of a replace that it refused.
    KeepsRefusedTerms,
    RelaysRepeat,
    CountsRepeat,
    CapsOverfill,
    NegativeLeaves,
    LosesUndo,
    ReopensClosed,
    LateFillTotals,
    RelaysLateAck,
    CountsLateAck,
    RelaysUnknownOrder,
    CountsUnknownOrder,
    MixedTotals,
    RelaysReference,
    CountsReference,
    RelaysCancelReject,
    /// Drops the venue's reject of a cancel or a replace.
    LosesCancelReject,
    /// Tells the venue that it does not know the correct trade that fills the order.
    DisputesLastTrade,
    /// Passes an awkward trade on twice, with two ExecIDs.
    RelaysTradeTwice,
    /// Keeps an awkward trade to itself, but passes its bust on.
    RelaysParkedBust,
}

/// What a correct OMS can choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Leaves the tick, the lot and the order state to the venue.
    Forwards,
    /// Refuses with ExecutionReport and OrderCancelReject.
    Refuses,
    /// Refuses with BusinessMessageReject.
    RefusesWithJ,
    /// Refuses with a session Reject.
    RefusesWith3,
    /// Holds a second request until the first one ends, and then forwards it.
    Holds,
    /// Refuses a second request only when the next venue report comes.
    RefusesLate,
    /// Reports a request as pending before it refuses it.
    PendingFirst,
    /// Tells the venue that it does not know a trade that does not fit.
    Disputes,
    /// Does not relay such a trade, and says nothing.
    Parks,
    /// Answers a copy and a late report with the state of the order.
    ReportsState,
    /// Answers a copy or a repeated fill after it has read the next venue report.
    ReportsStateLater,
    /// Passes the first report on again for a repeated one.
    RepeatsReport,
    /// Rejects a PossResend copy as a duplicate.
    RejectsCopy,
    /// Passes the totals of the venue on.
    TrustsTotals,
}

impl Style {
    pub const ALL: [Self; 14] = [
        Self::Forwards,
        Self::Refuses,
        Self::RefusesWithJ,
        Self::RefusesWith3,
        Self::Holds,
        Self::RefusesLate,
        Self::PendingFirst,
        Self::Disputes,
        Self::Parks,
        Self::ReportsState,
        Self::ReportsStateLater,
        Self::RepeatsReport,
        Self::RejectsCopy,
        Self::TrustsTotals,
    ];
}

#[derive(Debug, Clone)]
struct Book {
    ids: Vec<String>,
    current: String,
    symbol: String,
    side: String,
    qty: u128,
    cum: u128,
    /// Quantity times price, in millionths.
    notional: u128,
    closed: Option<&'static str>,
    pending: Option<&'static str>,
}

impl Book {
    fn leaves(&self) -> u128 {
        if self.closed.is_some() {
            0
        } else {
            self.qty.saturating_sub(self.cum)
        }
    }

    fn avg(&self) -> u128 {
        self.notional.checked_div(self.cum).unwrap_or_default()
    }

    fn status(&self) -> &'static str {
        match (self.closed, self.pending) {
            (Some(status), _) => status,
            (None, Some("F")) => "6",
            (None, Some(_)) => "E",
            _ if self.cum == 0 => "0",
            _ if self.cum >= self.qty => "2",
            _ => "1",
        }
    }
}

/// What the desk decides about one message.
pub enum Decision {
    /// The relay carries the message, perhaps with other fields.
    Relay(Vec<(u32, String)>),
    /// The desk answers alone.
    Done(Vec<(Leg, Msg)>),
    /// Both.
    Both(Vec<(u32, String)>, Vec<(Leg, Msg)>),
}

#[derive(Debug)]
pub struct Desk {
    client: Version,
    pub slip: Slip,
    pub style: Style,
    serial: u32,
    books: Vec<Book>,
    /// Venue ExecID to its quantity, its price and whether it still counts.
    execs: HashMap<String, (u128, u128, bool)>,
    held: Vec<Out>,
    /// The bust of this trade has no meaning for the client.
    parked: Vec<String>,
    last_trade: Option<Msg>,
    /// The order whose state the desk reports after this many more venue reports.
    later: Option<(usize, u8)>,
    /// Refusals that wait for the next venue report.
    late: Vec<(Leg, Msg)>,
    twice: bool,
}

fn qty(fields: &[(u32, String)], tag: u32) -> u128 {
    get(fields, tag).and_then(parse_qty).unwrap_or_default()
}

fn msg(kind: &str, fields: Vec<(u32, String)>) -> Msg {
    Msg {
        kind: kind.into(),
        fields,
    }
}

impl Desk {
    pub fn new(client: Version) -> Self {
        Self {
            client,
            slip: Slip::None,
            style: Style::Forwards,
            serial: 0,
            books: Vec::new(),
            execs: HashMap::new(),
            held: Vec::new(),
            parked: Vec::new(),
            last_trade: None,
            later: None,
            late: Vec::new(),
            twice: false,
        }
    }

    fn id(&mut self) -> String {
        self.serial += 1;
        format!("DESK-{}", self.serial)
    }

    fn book(&self, id: &str) -> Option<usize> {
        self.books
            .iter()
            .rposition(|b| b.ids.iter().any(|i| i == id))
    }

    pub fn request(&mut self, out: &Out) -> Decision {
        match out.kind {
            "D" => self.order(out),
            "F" | "G" => self.change(out),
            _ => Decision::Relay(out.fields.clone()),
        }
    }

    fn open(&mut self, fields: &[(u32, String)]) {
        let id = get(fields, 11).unwrap_or_default().to_owned();
        self.books.push(Book {
            ids: vec![id.clone()],
            current: id,
            symbol: get(fields, 55).unwrap_or_default().into(),
            side: get(fields, 54).unwrap_or("1").into(),
            qty: qty(fields, 38),
            cum: 0,
            notional: 0,
            closed: None,
            pending: None,
        });
    }

    #[allow(clippy::too_many_lines)] // One guard after another.
    fn order(&mut self, out: &Out) -> Decision {
        let mut fields = out.fields.clone();
        let resend = get(&fields, 97) == Some("Y");
        remove(&mut fields, 97);
        let id = get(&fields, 11).unwrap_or_default().to_owned();
        let known = self.book(&id);
        if resend && self.slip == Slip::IgnoresResentNew && known.is_none() {
            return Decision::Done(vec![]);
        }
        if let (true, Some(at)) = (resend, known) {
            if self.slip == Slip::TakesCopy {
                return Decision::Relay(fields);
            }
            return Decision::Done(match self.style {
                Style::ReportsState => vec![self.state(at, "I")],
                Style::ReportsStateLater => {
                    self.later = Some((at, 1));
                    vec![]
                }
                Style::RepeatsReport => {
                    let mut again = self.state(at, "I");
                    set(&mut again.1.fields, 17, "OMS-X2");
                    vec![again]
                }
                Style::RejectsCopy => vec![self.reject(&fields, "Duplicate")],
                Style::RefusesWithJ => vec![Self::business_reject("D", &id)],
                _ => vec![],
            });
        }
        let ord_type = get(&fields, 40).unwrap_or_default();
        let off = |tag, step: u128| !qty(&fields, tag).is_multiple_of(step);
        let (off_tick, off_lot) = (off(44, ONE / 100), off(38, ONE));
        let reason = if known.is_some() {
            "Duplicate ClOrdID"
        } else if get(&fields, 54).is_none() {
            "Side is missing"
        } else if !matches!(ord_type, "1" | "2" | "3" | "4") {
            "Wrong OrdType"
        } else if qty(&fields, 38) == 0 {
            "Wrong quantity"
        } else if get(&fields, 55) == Some("BLOCKED") {
            "Instrument not allowed"
        } else if off_tick || off_lot {
            if self.slip == Slip::RepairsOrder {
                for (tag, step) in [(44, ONE / 100), (38, ONE)] {
                    if get(&fields, tag).is_some() {
                        let value = qty(&fields, tag) / step * step;
                        set(&mut fields, tag, &format_qty(value));
                    }
                }
                self.open(&fields);
                return Decision::Relay(fields);
            }
            // Without a rule of its own, the OMS cannot know.
            if self.style == Style::Forwards && self.slip == Slip::None {
                self.open(&fields);
                return Decision::Relay(fields);
            }
            "Off the tick or the lot"
        } else {
            self.open(&fields);
            return Decision::Relay(fields);
        };
        let refusal = match self.style {
            Style::RefusesWithJ => Self::business_reject("D", &id),
            Style::RefusesWith3 => Self::session_reject("D"),
            _ => self.reject(&fields, reason),
        };
        match self.slip {
            Slip::IgnoresOrder => Decision::Done(vec![]),
            Slip::TakesOrder => Decision::Relay(fields),
            Slip::RefusesAndTakesOrder => Decision::Both(fields, vec![refusal]),
            Slip::RepairsOrder => {
                set(&mut fields, 54, "1");
                Decision::Relay(fields)
            }
            Slip::AcksOrder => {
                let mut ack = refusal;
                set(&mut ack.1.fields, 150, "0");
                set(&mut ack.1.fields, 39, "0");
                Decision::Done(vec![ack])
            }
            Slip::RejectsWithLeaves => {
                let mut reject = refusal;
                set(&mut reject.1.fields, 151, "50");
                Decision::Done(vec![reject])
            }
            Slip::UsedExecId => {
                let mut reject = refusal;
                remove(&mut reject.1.fields, 17);
                Decision::Done(vec![reject])
            }
            _ => Decision::Done(vec![refusal]),
        }
    }

    #[allow(clippy::too_many_lines)] // One guard after another.
    fn change(&mut self, out: &Out) -> Decision {
        let fields = out.fields.clone();
        let orig = get(&fields, 41).unwrap_or_default().to_owned();
        let id = get(&fields, 11).unwrap_or_default().to_owned();
        let at = self.book(&orig);
        let below = at.is_some_and(|at| out.kind == "G" && qty(&fields, 38) < self.books[at].cum);
        let state = at.map(|at| {
            (
                self.books[at].closed.is_some() || self.books[at].leaves() == 0,
                self.books[at].pending,
            )
        });
        let faulty = !matches!(state, Some((false, None))) || below;
        if !faulty {
            let at = at.unwrap();
            self.books[at].ids.push(id);
            self.books[at].pending = Some(out.kind);
            return Decision::Relay(fields);
        }
        if self.slip == Slip::IgnoresRequest {
            return Decision::Done(vec![]);
        }
        if self.style == Style::Holds && matches!(state, Some((false, Some(_)))) {
            self.held.push(out.clone());
            return Decision::Done(vec![]);
        }
        let own = [
            Slip::RefusesAndTakesRequest,
            Slip::RejectsOrderForRequest,
            Slip::WrongRequestStatus,
            Slip::WrongRequestId,
            Slip::WrongResponseTo,
            Slip::KeepsRefusedTerms,
        ];
        if self.style == Style::Forwards && !own.contains(&self.slip) {
            return Decision::Relay(fields);
        }
        let status = at.map_or("8", |at| self.books[at].status());
        let reason = match state {
            None => "1",
            Some((_, Some(_))) => "3",
            _ => "0",
        };
        let refusal = match self.style {
            Style::RefusesWithJ => Self::business_reject(out.kind, &id),
            Style::RefusesWith3 => Self::session_reject(out.kind),
            _ => {
                let answer = |fault, wrong: &str, right: &str| {
                    if self.slip == fault { wrong } else { right }.to_owned()
                };
                let other = if out.kind == "F" { "2" } else { "1" };
                let own = if out.kind == "F" { "1" } else { "2" };
                let fields = vec![
                    (37, "OMS-ORDER".into()),
                    (11, id.clone()),
                    (41, answer(Slip::WrongRequestId, "OTHER", &orig)),
                    (39, answer(Slip::WrongRequestStatus, "7", status)),
                    (434, answer(Slip::WrongResponseTo, other, own)),
                    (102, reason.into()),
                    (58, "Not possible".into()),
                ];
                (Leg::Client, msg("9", fields))
            }
        };
        if self.style == Style::RefusesLate && matches!(state, Some((false, Some(_)))) {
            self.late.push(refusal);
            return Decision::Done(vec![]);
        }
        if let (Style::PendingFirst, Some(at), Some((false, _))) = (self.style, at, state) {
            let mut pending = self.state(at, "I");
            let code = if out.kind == "F" { "6" } else { "E" };
            for (tag, value) in [(11, id.as_str()), (41, &orig), (150, code), (39, code)] {
                set(&mut pending.1.fields, tag, value);
            }
            set(&mut pending.1.fields, 20, "0");
            return Decision::Done(vec![pending, refusal]);
        }
        match self.slip {
            Slip::RefusesAndTakesRequest => Decision::Both(fields, vec![refusal]),
            Slip::RejectsOrderForRequest => {
                Decision::Done(vec![self.reject(&fields, "Not possible")])
            }
            Slip::KeepsRefusedTerms => {
                if let Some(at) = at {
                    self.books[at].qty = qty(&fields, 38);
                }
                Decision::Done(vec![refusal])
            }
            _ => Decision::Done(vec![refusal]),
        }
    }

    /// The requests that waited for the end of an open one.
    pub fn released(&mut self) -> Vec<Out> {
        let Some(book) = self.books.last().filter(|b| b.pending.is_none()) else {
            return Vec::new();
        };
        let mut held = std::mem::take(&mut self.held);
        for out in &mut held {
            set(&mut out.fields, 41, &book.current);
        }
        held
    }

    fn reject(&mut self, order: &[(u32, String)], text: &str) -> (Leg, Msg) {
        let copy = |tag, other: &str| (tag, get(order, tag).unwrap_or(other).to_owned());
        let mut fields = vec![
            (37, "NONE".into()),
            copy(11, ""),
            (17, self.id()),
            (150, "8".into()),
            (39, "8".into()),
            copy(55, ""),
            copy(54, "1"),
            (14, "0".into()),
            (151, "0".into()),
            (6, "0".into()),
            (58, text.into()),
        ];
        if self.client == Version::Fix42 {
            fields.push((20, "0".into()));
        }
        (Leg::Client, msg("8", fields))
    }

    fn business_reject(kind: &str, id: &str) -> (Leg, Msg) {
        let fields = vec![
            (372, kind.into()),
            (379, id.into()),
            (380, "0".into()),
            (58, "Not possible".into()),
        ];
        (Leg::Client, msg("j", fields))
    }

    fn session_reject(kind: &str) -> (Leg, Msg) {
        let fields = vec![(45, "7".into()), (372, kind.into()), (373, "5".into())];
        (Leg::Client, msg("3", fields))
    }

    /// The state of an order, as a status report or with another ExecType.
    fn state(&mut self, at: usize, exec_type: &str) -> (Leg, Msg) {
        let exec = self.id();
        let book = &self.books[at];
        let old = self.client == Version::Fix42;
        let status = book.status();
        let mut fields = vec![
            (37, "OMS-ORDER".into()),
            (11, book.current.clone()),
            (17, exec),
            (
                150,
                if old && exec_type == "I" {
                    status
                } else {
                    exec_type
                }
                .into(),
            ),
            (39, status.into()),
            (55, book.symbol.clone()),
            (54, book.side.clone()),
            (14, format_qty(book.cum)),
            (151, format_qty(book.leaves())),
            (6, format_qty(book.avg())),
        ];
        if old {
            fields.push((20, if exec_type == "I" { "3" } else { "0" }.into()));
        }
        (Leg::Client, msg("8", fields))
    }

    /// `back` finds the client ClOrdID for a venue ClOrdID.
    #[allow(clippy::too_many_lines)] // One guard after another.
    pub fn reply(&mut self, out: &Out, back: &HashMap<String, String>, meaning: &str) -> Decision {
        let mut fields = out.fields.clone();
        remove(&mut fields, 97);
        if !matches!(out.kind, "8" | "9") {
            return Decision::Relay(fields);
        }
        let venue_id = get(&fields, 11).unwrap_or_default();
        let client_id = back.get(venue_id).cloned();
        if out.kind == "9" {
            if self.slip == Slip::LosesCancelReject {
                return Decision::Done(vec![]);
            }
            let Some(at) = client_id.as_deref().and_then(|id| self.book(id)) else {
                // The reject of a request that names no known order.
                let relays = client_id.is_some() || self.slip == Slip::RelaysCancelReject;
                return if relays {
                    Decision::Relay(fields)
                } else {
                    Decision::Done(vec![])
                };
            };
            // The reject of a second request leaves the first one open.
            if !matches!(get(&fields, 39), Some("6" | "E")) {
                self.books[at].pending = None;
            }
            return Decision::Relay(fields);
        }
        let Some(at) = client_id.as_deref().and_then(|id| self.book(id)) else {
            if client_id.is_some() {
                return Decision::Relay(fields);
            }
            let live = self.books.len().saturating_sub(1);
            return match self.slip {
                Slip::RelaysUnknownOrder => {
                    let current = &self.books[live].current;
                    let id = back
                        .iter()
                        .find(|(_, client)| *client == current)
                        .unwrap()
                        .0;
                    set(&mut fields, 11, id);
                    Decision::Relay(fields)
                }
                Slip::CountsUnknownOrder => {
                    self.books[live].cum += qty(&fields, 32);
                    Decision::Done(vec![])
                }
                _ => Decision::Done(vec![]),
            };
        };
        let exec = get(&fields, 17).unwrap_or_default().to_owned();
        if self.execs.contains_key(&exec) {
            match self.slip {
                Slip::RelaysRepeat => return Decision::Relay(fields),
                Slip::CountsRepeat => {
                    self.books[at].cum += qty(&fields, 32);
                    return Decision::Done(vec![]);
                }
                _ => {}
            }
            return Decision::Done(match (self.style, self.last_trade.clone()) {
                (Style::RepeatsReport, Some(trade)) => vec![(Leg::Client, trade)],
                (Style::ReportsState, _) => vec![self.state(at, "I")],
                (Style::ReportsStateLater, _) => {
                    self.later = Some((at, 2));
                    vec![]
                }
                (Style::RefusesWithJ, _) => vec![(Leg::Venue, msg("j", vec![(372, "8".into())]))],
                (Style::RefusesWith3, _) => vec![(Leg::Venue, msg("3", vec![(372, "8".into())]))],
                _ => vec![],
            });
        }
        let last = (qty(&fields, 32), qty(&fields, 31));
        let reference = get(&fields, 19).unwrap_or_default().to_owned();
        match meaning {
            "trade" => return self.trade(at, exec, last, fields),
            "bust" | "correct" => {
                let live = self.execs.get(&reference).filter(|(_, _, live)| *live);
                let Some((old_qty, old_price, _)) = live.copied() else {
                    return match self.slip {
                        Slip::RelaysReference => Decision::Relay(fields),
                        Slip::CountsReference => {
                            let book = &mut self.books[at];
                            book.cum = if meaning == "bust" {
                                book.cum - 10 * ONE
                            } else {
                                book.cum + 10 * ONE
                            };
                            Decision::Done(vec![])
                        }
                        _ if self.style == Style::ReportsState => {
                            Decision::Done(vec![self.state(at, "I")])
                        }
                        _ => Decision::Done(vec![]),
                    };
                };
                let book = &mut self.books[at];
                let mut entry = (old_qty, old_price, true);
                book.notional -= old_qty / ONE * old_price * ONE;
                if meaning == "bust" {
                    book.cum -= old_qty;
                    entry.2 = false;
                } else {
                    entry.1 = last.1;
                    book.notional += old_qty / ONE * last.1 * ONE;
                }
                self.execs.insert(reference.clone(), entry);
                self.execs.insert(exec, (0, 0, false));
                if self.slip == Slip::LosesUndo || self.parked.contains(&reference) {
                    return Decision::Done(vec![]);
                }
                return Decision::Relay(fields);
            }
            _ => {}
        }
        self.execs.insert(exec, (0, 0, false));
        let exec_type = get(&fields, 150).unwrap_or_default().to_owned();
        let new_id = client_id.unwrap_or_default();
        let new_qty = qty(&fields, 38);
        let book = &mut self.books[at];
        match exec_type.as_str() {
            "0" if book.cum > 0 => {
                return match (self.slip, self.style) {
                    (Slip::RelaysLateAck, _) => Decision::Relay(fields),
                    (Slip::CountsLateAck, _) => {
                        self.books[at].cum = 0;
                        Decision::Done(vec![])
                    }
                    (_, Style::ReportsState) => Decision::Done(vec![self.state(at, "0")]),
                    _ => Decision::Done(vec![]),
                };
            }
            "3" => book.closed = Some("3"),
            "4" => book.closed = Some("4"),
            "8" => book.closed = Some("8"),
            "C" => book.closed = Some("C"),
            "5" => {
                book.current = new_id;
                book.qty = new_qty;
            }
            "D" => book.qty = new_qty,
            _ => {}
        }
        if matches!(exec_type.as_str(), "4" | "5" | "8" | "C") {
            book.pending = None;
        }
        Decision::Relay(fields)
    }

    fn trade(
        &mut self,
        at: usize,
        exec: String,
        (size, price): (u128, u128),
        mut fields: Vec<(u32, String)>,
    ) -> Decision {
        let book = &mut self.books[at];
        let odd = size > book.leaves();
        let told = [14, 151].map(|tag| qty(&fields, tag));
        book.cum += size;
        book.notional += size / ONE * price * ONE;
        self.execs.insert(exec.clone(), (size, price, true));
        let right = [book.cum, book.leaves()];
        let wrong_totals = told != right;
        let held = matches!(self.style, Style::Parks | Style::Disputes);
        if (odd || wrong_totals) && held && self.slip == Slip::None {
            self.parked.push(exec.clone());
            let dispute = vec![(37, "V".into()), (17, exec), (127, "C".into())];
            return Decision::Done(if self.style == Style::Disputes {
                vec![(Leg::Venue, msg("Q", dispute))]
            } else {
                vec![]
            });
        }
        let withholds = self.slip == Slip::RelaysParkedBust;
        if (odd || wrong_totals) && withholds {
            return Decision::Done(vec![]);
        }
        let closed = book.closed.is_some();
        if self.style != Style::TrustsTotals || !wrong_totals {
            set(&mut fields, 14, &format_qty(book.cum));
            set(&mut fields, 151, &format_qty(book.leaves()));
            set(&mut fields, 6, &format_qty(book.avg()));
        }
        match self.slip {
            Slip::CapsOverfill if odd && !closed => {
                set(&mut fields, 14, &format_qty(book.qty));
            }
            Slip::NegativeLeaves if odd && !closed => set(&mut fields, 151, "-20"),
            Slip::ReopensClosed if closed => {
                set(&mut fields, 39, "1");
                set(&mut fields, 151, &format_qty(book.qty - book.cum));
            }
            Slip::LateFillTotals if closed => set(&mut fields, 14, "0"),
            Slip::DisputesLastTrade if !odd && !wrong_totals && right[1] == 0 => {
                let dispute = vec![(37, "V".into()), (17, exec), (127, "C".into())];
                return Decision::Both(fields, vec![(Leg::Venue, msg("Q", dispute))]);
            }
            Slip::RelaysTradeTwice if odd || wrong_totals => self.twice = true,
            Slip::MixedTotals if wrong_totals => set(&mut fields, 14, &format_qty(told[0])),
            _ => {}
        }
        Decision::Relay(fields)
    }

    /// Keeps the last trade that the client got, and adds a report that waited for it.
    pub fn sent(&mut self, sent: &mut Vec<(Leg, Msg)>, meaning: &str) {
        if std::mem::take(&mut self.twice) {
            let (leg, mut again) = sent[0].clone();
            set(&mut again.fields, 17, "TWICE");
            sent.push((leg, again));
        }
        if !meaning.is_empty() {
            sent.splice(0..0, std::mem::take(&mut self.late));
        }
        if meaning == "trade" {
            let trade = sent.iter().find(|(leg, _)| *leg == Leg::Client);
            self.last_trade = trade.map(|(_, msg)| msg.clone()).or(self.last_trade.take());
        }
        if !meaning.is_empty()
            && let Some((at, left)) = self.later.take()
        {
            if left == 1 {
                sent.push(self.state(at, "I"));
            } else {
                self.later = Some((at, left - 1));
            }
        }
    }
}
