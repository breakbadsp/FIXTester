//! The venue's view of the one order in a scenario, and the reports it produces.
use super::script::{Part, Reply, Request};
use crate::model::execution::{Action, format_qty};
use fix_dict::Version;

/// Prices use six decimal places, as in the execution report editor.
pub(super) const SCALE: u128 = 1_000_000;
/// The price step for a reprice or a trade correction: 0.01.
const TICK: u128 = SCALE / 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pending {
    Cancel,
    Replace { qty: u64, price: u128 },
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

/// One expected report, before a leg encodes it in its FIX version.
#[derive(Debug, Clone)]
pub(super) struct Report {
    pub action: Action,
    /// The OrdStatus that every version shares. A replace in FIX 4.2 and 4.3 sends 5 instead.
    pub status: &'static str,
    pub qty: u64,
    pub price: u128,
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
        self.action.msg_type()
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
    pub side: String,
    pub qty: u64,
    pub price: u128,
    cum: u64,
    notional: u128,
    pub fills: Vec<Fill>,
    terminal: Option<&'static str>,
    pub pending: Option<Pending>,
    pub client: Chain,
    pub venue: Chain,
    /// The venue OrderID (37).
    pub id: String,
}

impl Order {
    pub fn new(symbol: &str, side: &str, qty: u64, price: u128, order_id: String) -> Self {
        Self {
            symbol: symbol.to_owned(),
            side: side.to_owned(),
            qty,
            price,
            cum: 0,
            notional: 0,
            fills: Vec::new(),
            terminal: None,
            pending: None,
            client: Chain::default(),
            venue: Chain::default(),
            id: order_id,
        }
    }

    /// The terms that a client request carries.
    pub fn terms(&self, request: Request) -> (u64, u128) {
        match request {
            Request::ReplaceQty => (self.qty + self.qty / 2, self.price),
            Request::ReplacePrice => (self.qty, self.price + TICK),
            Request::New | Request::Cancel => (self.qty, self.price),
        }
    }

    fn base(&self) -> &'static str {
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

    fn status(&self) -> &'static str {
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

    /// Apply a venue reply and return the report that both legs must carry.
    #[allow(clippy::too_many_lines)] // One flat arm for each venue reply.
    pub fn apply(&mut self, reply: Reply) -> Report {
        let mut last = None;
        let mut reference = None;
        let mut answers = false;
        let mut reject_reason = "";
        let action = match reply {
            Reply::Ack => Action::Acknowledge,
            Reply::Fill(part) => {
                let qty = match part {
                    Part::Tenths(n) => self.qty * n / 10,
                    Part::Rest => self.qty - self.cum,
                };
                self.cum += qty;
                self.notional += u128::from(qty) * self.price;
                self.fills.push(Fill {
                    venue_exec: String::new(),
                    client_exec: None,
                    qty,
                    price: self.price,
                    completed: self.cum >= self.qty,
                });
                last = Some((qty, self.price));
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
            Reply::Replaced => {
                answers = true;
                if let Some(Pending::Replace { qty, price }) = self.pending {
                    self.qty = qty;
                    self.price = price;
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
                fill.price += TICK;
                self.notional += u128::from(fill.qty) * TICK;
                last = Some((fill.qty, fill.price));
                reference = Some(index);
                Action::Correct
            }
        };
        let report = Report {
            action,
            status: self.status(),
            qty: self.qty,
            price: self.price,
            cum: self.cum,
            leaves: self.leaves(),
            avg: self.avg(),
            last,
            client: ids(&self.client, answers),
            venue: ids(&self.venue, answers),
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
    pub fn venue_report(
        &self,
        report: &Report,
        version: Version,
        exec_id: &str,
        time: &str,
    ) -> Vec<(u32, String)> {
        let (id, orig) = &report.venue;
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
            (55, self.symbol.clone()),
            (54, self.side.clone()),
            (38, report.qty.to_string()),
            (40, "2".to_owned()),
            (44, format_qty(report.price)),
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
        if report.action == Action::Restate && carries(version, 378) {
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

fn carries(version: Version, tag: u32) -> bool {
    version
        .dictionary()
        .message("8")
        .is_some_and(|message| message.body.contains(tag))
}
