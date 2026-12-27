//! The venue's view of the one order in a scenario, and the reports it produces.
use super::Options;
use super::script::{OrderSpec, Part, Reply, Request};
use crate::model::execution::{Action, format_qty};
use fix_dict::Version;

/// Prices use six decimal places, as in the execution report editor.
pub(super) const SCALE: u128 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pending {
    Cancel,
    Replace {
        qty: u64,
        price: u128,
        stop_px: Option<u128>,
    },
}

#[derive(Debug, Clone)]
pub(super) struct Fill {
    pub venue_exec: String,
    pub client_exec: Option<String>,
    qty: u64,
    price: u128,
    completed: bool,
}

/// The ClOrdID chain on one leg.
#[derive(Debug, Clone, Default)]
pub(super) struct Chain {
    pub current: String,
    pub pending: Option<String>,
    pub used: Vec<String>,
}

impl Chain {
    pub fn fresh(&self, id: &str) -> bool {
        !id.is_empty() && !self.used.iter().any(|used| used == id)
    }
    pub fn start(&mut self, id: &str) {
        id.clone_into(&mut self.current);
        self.used.push(id.to_owned());
    }
    pub fn propose(&mut self, id: &str) {
        self.pending = Some(id.to_owned());
        self.used.push(id.to_owned());
    }
}

/// Non-ExecutionReport / non-OrderCancelReject replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Special {
    None,
    BusinessReject,
    MassCancelAck,
}

/// One expected report, before a leg encodes it in its FIX version.
#[derive(Debug, Clone)]
pub(super) struct Report {
    pub action: Action,
    pub special: Special,
    /// The OrdStatus that every version shares. A replace in FIX 4.2 and 4.3 sends 5 instead.
    pub status: &'static str,
    pub qty: u64,
    pub price: u128,
    pub stop_px: Option<u128>,
    pub cum: u64,
    pub leaves: u64,
    pub avg: u128,
    pub last: Option<(u64, u128)>,
    /// ClOrdID and OrigClOrdID on the client leg. A report that answers a request carries the
    /// request as 11 and the live order as 41.
    pub client: (String, Option<String>),
    pub venue: (String, Option<String>),
    /// The fill that a bust or a correction refers to.
    pub reference: Option<usize>,
    pub reject_reason: &'static str,
}

impl Report {
    pub fn kind(&self) -> &'static str {
        match self.special {
            Special::None => self.action.msg_type(),
            Special::BusinessReject => "j",
            Special::MassCancelAck => "r",
        }
    }

    pub fn ord_status(&self, version: Version) -> &'static str {
        if self.action == Action::Replace && version != Version::Fix44 {
            "5"
        } else {
            self.status
        }
    }

    pub fn exec_type(&self, version: Version, fills: &[Fill]) -> String {
        let fill_type = match self.reference.and_then(|i| fills.get(i)) {
            Some(fill) if fill.completed => "2",
            _ => "1",
        };
        self.action
            .exec_type(version, self.ord_status(version), fill_type)
    }

    pub fn response_to(&self) -> &'static str {
        if self.action == Action::RejectReplace {
            "2"
        } else {
            "1"
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Order {
    pub symbol: String,
    /// The symbol that the venue received. An OMS can map it.
    pub venue_symbol: String,
    /// The price step for a reprice or a trade correction.
    tick: u128,
    pub side: String,
    pub spec: OrderSpec,
    pub qty: u64,
    pub price: u128,
    pub stop_px: Option<u128>,
    pub expire_date: Option<String>,
    pub cum: u64,
    notional: u128,
    pub fills: Vec<Fill>,
    terminal: Option<&'static str>,
    pub pending: Option<Pending>,
    pub client: Chain,
    pub venue: Chain,
    /// The ClOrdIDs of a mass cancel on the client and the venue leg.
    pub mass: (String, String),
    /// The venue OrderID (37).
    pub id: String,
}

impl Order {
    pub fn new(
        options: &Options,
        price: u128,
        spec: OrderSpec,
        expire_date: Option<String>,
        order_id: String,
    ) -> Self {
        let stop_px = matches!(spec.ord_type, "3" | "4").then_some(price + options.tick);
        let symbol = options.symbol.trim();
        Self {
            symbol: symbol.to_owned(),
            venue_symbol: symbol.to_owned(),
            tick: options.tick,
            side: options.side.clone(),
            spec,
            qty: options.qty,
            price,
            stop_px,
            expire_date,
            cum: 0,
            notional: 0,
            fills: Vec::new(),
            terminal: None,
            pending: None,
            client: Chain::default(),
            venue: Chain::default(),
            mass: Default::default(),
            id: order_id,
        }
    }

    pub fn has_limit_price(&self) -> bool {
        matches!(self.spec.ord_type, "2" | "4")
    }

    /// The terms that a client request carries: `(qty, price, stop_px)`.
    pub fn terms(&self, request: Request) -> (u64, u128, Option<u128>) {
        match request {
            Request::ReplaceQty => (self.qty + self.qty / 2, self.price, self.stop_px),
            Request::ReplaceQtyDown => (self.qty * 6 / 10, self.price, self.stop_px),
            Request::ReplaceQtyToCum => (self.cum.max(1), self.price, self.stop_px),
            Request::ReplaceQtyBelowCum => ((self.cum / 2).max(1), self.price, self.stop_px),
            Request::ReplacePrice => (
                self.qty,
                self.price + self.tick,
                self.stop_px.map(|s| s + self.tick),
            ),
            Request::ReplacePriceAndQty => (
                self.qty + self.qty / 2,
                self.price + self.tick,
                self.stop_px.map(|s| s + self.tick),
            ),
            Request::New | Request::Cancel | Request::Status | Request::MassCancel => {
                (self.qty, self.price, self.stop_px)
            }
        }
    }

    /// The venue holds the order and can still fill it.
    pub fn open(&self) -> bool {
        !self.venue.current.is_empty() && self.leaves() > 0
    }

    /// The OrdStatus without the open request.
    pub fn base(&self) -> &'static str {
        if let Some(status) = self.terminal {
            status
        } else if self.cum == 0 {
            "0"
        } else if self.cum >= self.qty {
            "2"
        } else {
            "1"
        }
    }

    pub fn status(&self) -> &'static str {
        // FIX ranks Pending Cancel and Pending Replace above Filled.
        match (self.terminal, self.pending) {
            (None, Some(Pending::Cancel)) => "6",
            (None, Some(Pending::Replace { .. })) => "E",
            _ => self.base(),
        }
    }

    fn leaves(&self) -> u64 {
        if self.terminal.is_some() {
            0
        } else {
            self.qty.saturating_sub(self.cum)
        }
    }

    fn avg(&self) -> u128 {
        if self.cum == 0 {
            0
        } else {
            self.notional / u128::from(self.cum)
        }
    }

    fn exec_price(&self) -> u128 {
        if self.spec.ord_type == "3" {
            self.stop_px.unwrap_or(self.price)
        } else {
            self.price
        }
    }

    /// Apply a venue reply and return the report that both legs must carry.
    #[allow(clippy::too_many_lines)] // One flat arm for each venue reply.
    pub fn apply(&mut self, reply: Reply) -> Report {
        let mut last = None;
        let mut reference = None;
        let mut answers = false;
        let mut reject_reason = "";
        let mut override_status = None;
        let mut special = Special::None;
        let action = match reply {
            Reply::PendingNew => {
                override_status = Some("A");
                Action::PendingNew
            }
            Reply::Ack => Action::Acknowledge,
            Reply::Fill(part) => {
                let qty = match part {
                    Part::Tenths(n) => self.qty * n / 10,
                    Part::Rest => self.qty - self.cum,
                    Part::Over(n) => self.qty - self.cum + self.qty * n / 10,
                };
                let px = self.exec_price();
                self.cum += qty;
                self.notional += u128::from(qty) * px;
                self.fills.push(Fill {
                    venue_exec: String::new(),
                    client_exec: None,
                    qty,
                    price: px,
                    completed: self.cum >= self.qty,
                });
                last = Some((qty, px));
                if self.cum >= self.qty {
                    Action::FullFill
                } else {
                    Action::PartialFill
                }
            }
            Reply::Reject => {
                self.terminal = Some("8");
                Action::Reject
            }
            Reply::PendingCancel => {
                answers = true;
                Action::PendingCancel
            }
            Reply::PendingReplace => {
                answers = true;
                Action::PendingReplace
            }
            Reply::Canceled => {
                answers = true;
                self.terminal = Some("4");
                Action::Cancel
            }
            Reply::UnsolicitedCancel => {
                self.terminal = Some("4");
                Action::Cancel
            }
            Reply::DoneForDay => {
                self.terminal = Some("3");
                Action::DoneForDay
            }
            Reply::Expire => {
                self.terminal = Some("C");
                Action::Expire
            }
            Reply::Stopped => {
                override_status = Some("7");
                Action::Stopped
            }
            Reply::Suspended => {
                override_status = Some("9");
                Action::Suspended
            }
            Reply::Calculated => {
                override_status = Some("B");
                Action::Calculated
            }
            Reply::Replaced => {
                answers = true;
                if let Some(Pending::Replace {
                    qty,
                    price,
                    stop_px,
                }) = self.pending
                {
                    self.qty = qty;
                    self.price = price;
                    self.stop_px = stop_px;
                }
                self.pending = None;
                Action::Replace
            }
            Reply::CancelReject | Reply::ReplaceReject => {
                answers = true;
                self.pending = None;
                reject_reason = if self.cum >= self.qty { "0" } else { "2" };
                if reply == Reply::CancelReject {
                    Action::RejectCancel
                } else {
                    Action::RejectReplace
                }
            }
            Reply::Restate => {
                self.qty = self.qty * 8 / 10;
                Action::Restate
            }
            Reply::Bust => {
                let index = self.fills.len() - 1;
                let fill = &self.fills[index];
                self.cum -= fill.qty;
                self.notional -= u128::from(fill.qty) * fill.price;
                reference = Some(index);
                Action::Bust
            }
            Reply::Correct => {
                let index = self.fills.len() - 1;
                let fill = &mut self.fills[index];
                fill.price += self.tick;
                self.notional += u128::from(fill.qty) * self.tick;
                last = Some((fill.qty, fill.price));
                reference = Some(index);
                Action::Correct
            }
            Reply::StatusReport => Action::Status,
            Reply::BusinessReject => {
                special = Special::BusinessReject;
                self.terminal = Some("8");
                Action::Reject
            }
            Reply::MassCancelAck => {
                special = Special::MassCancelAck;
                Action::Cancel
            }
        };
        let mass = |id: &String| (id.clone(), None);
        let (client, venue) = if special == Special::MassCancelAck {
            (mass(&self.mass.0), mass(&self.mass.1))
        } else {
            (ids(&self.client, answers), ids(&self.venue, answers))
        };
        let report = Report {
            action,
            special,
            status: override_status.unwrap_or_else(|| self.status()),
            qty: self.qty,
            price: self.price,
            stop_px: self.stop_px,
            cum: self.cum,
            leaves: self.leaves(),
            avg: self.avg(),
            last,
            client,
            venue,
            reference,
            reject_reason,
        };
        if answers && matches!(action, Action::Replace) {
            self.client.current = self.client.pending.take().unwrap_or_default();
            self.venue.current = self.venue.pending.take().unwrap_or_default();
        } else if answers
            && matches!(
                action,
                Action::Cancel | Action::RejectCancel | Action::RejectReplace
            )
        {
            self.client.pending = None;
            self.venue.pending = None;
        }
        report
    }

    /// Fields of a venue report, in the venue's FIX version.
    #[allow(clippy::too_many_lines)] // Encodes 8, 9, j, and r venue replies.
    pub fn venue_report(
        &self,
        report: &Report,
        version: Version,
        exec_id: &str,
        time: &str,
    ) -> Vec<(u32, String)> {
        let (id, orig) = &report.venue;
        if report.special == Special::BusinessReject {
            return vec![
                (372, if self.spec.multileg { "AB" } else { "D" }.to_owned()),
                (380, "0".to_owned()),
                (379, id.clone()),
                (58, "FIXTester venue business reject".to_owned()),
            ];
        }
        if report.special == Special::MassCancelAck {
            return vec![
                (11, id.clone()),
                (37, self.id.clone()),
                (530, "1".to_owned()),
                (531, "1".to_owned()),
                (55, self.venue_symbol.clone()),
                (60, time.to_owned()),
            ];
        }
        let mut fields = vec![(37, self.id.clone()), (11, id.clone())];
        if let Some(orig) = orig {
            fields.push((41, orig.clone()));
        }
        if report.kind() == "9" {
            fields.extend([
                (39, report.ord_status(version).to_owned()),
                (434, report.response_to().to_owned()),
                (102, report.reject_reason.to_owned()),
                (58, "FIXTester venue rejects the request".to_owned()),
            ]);
            return fields;
        }
        fields.extend([
            (17, exec_id.to_owned()),
            (150, report.exec_type(version, &self.fills)),
            (39, report.ord_status(version).to_owned()),
            (55, self.venue_symbol.clone()),
            (54, self.side.clone()),
            (38, report.qty.to_string()),
            (40, self.spec.ord_type.to_owned()),
        ]);
        if self.has_limit_price() {
            fields.push((44, format_qty(report.price)));
        }
        if let Some(stop_px) = report.stop_px {
            fields.push((99, format_qty(stop_px)));
        }
        fields.extend([
            (14, report.cum.to_string()),
            (151, report.leaves.to_string()),
            (6, format_qty(report.avg)),
        ]);
        if version == Version::Fix42 {
            fields.push((20, report.action.transaction().to_owned()));
        }
        match report.last {
            Some((qty, price)) => fields.extend([(32, qty.to_string()), (31, format_qty(price))]),
            None if version == Version::Fix42 => {
                fields.extend([(32, "0".to_owned()), (31, "0".to_owned())]);
            }
            None => {}
        }
        if let Some(index) = report.reference {
            fields.push((19, self.fills[index].venue_exec.clone()));
        }
        if report.action == Action::Restate {
            fields.push((378, "4".to_owned()));
        }
        if report.action == Action::Reject {
            fields.push((58, "FIXTester venue rejects the order".to_owned()));
        }
        fields.push((60, time.to_owned()));
        fields
    }
}

fn ids(chain: &Chain, answers: bool) -> (String, Option<String>) {
    match (answers, &chain.pending) {
        (true, Some(pending)) => (pending.clone(), Some(chain.current.clone())),
        _ => (chain.current.clone(), None),
    }
}
