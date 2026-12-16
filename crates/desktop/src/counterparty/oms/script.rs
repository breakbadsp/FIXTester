use serde::{Deserialize, Serialize};

/// A client request. Each one must reach the venue leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
    New,
    Cancel,
    /// Raise the quantity by half.
    ReplaceQty,
    /// Raise the limit price by one tick.
    ReplacePrice,
}

/// A fill size as tenths of the current order quantity, or the remainder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Tenths(u64),
    Rest,
}

/// A venue reply. The client leg must receive its mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reply {
    Ack,
    Fill(Part),
    Reject,
    PendingCancel,
    Canceled,
    CancelReject,
    PendingReplace,
    Replaced,
    ReplaceReject,
    UnsolicitedCancel,
    DoneForDay,
    Expire,
    /// Lower the quantity to eight tenths.
    Restate,
    /// Bust the last fill.
    Bust,
    /// Raise the price of the last fill by one tick.
    Correct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Client(Request),
    Venue(Reply),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    NewAck,
    FullFill,
    PartialFills,
    VenueReject,
    Cancel,
    CancelAfterPartial,
    CancelReject,
    CancelTooLate,
    Replace,
    ReplaceAfterPartial,
    ReplaceReject,
    FillWhileCancelPending,
    FillWhileReplacePending,
    UnsolicitedCancel,
    DoneForDay,
    Expire,
    Restate,
    TradeBust,
    TradeCorrect,
}

use Part::{Rest, Tenths};
use Reply::{
    Ack, Bust, CancelReject, Canceled, Correct, DoneForDay, Expire, Fill, PendingCancel,
    PendingReplace, Reject, ReplaceReject, Replaced, Restate, UnsolicitedCancel,
};
use Request::{Cancel, New, ReplacePrice, ReplaceQty};
use Step::{Client as C, Venue as V};

#[derive(Debug, Serialize)]
pub struct Entry {
    pub scenario: Scenario,
    pub title: &'static str,
}

impl Scenario {
    pub const ALL: [Self; 19] = [
        Self::NewAck,
        Self::FullFill,
        Self::PartialFills,
        Self::VenueReject,
        Self::Cancel,
        Self::CancelAfterPartial,
        Self::CancelReject,
        Self::CancelTooLate,
        Self::Replace,
        Self::ReplaceAfterPartial,
        Self::ReplaceReject,
        Self::FillWhileCancelPending,
        Self::FillWhileReplacePending,
        Self::UnsolicitedCancel,
        Self::DoneForDay,
        Self::Expire,
        Self::Restate,
        Self::TradeBust,
        Self::TradeCorrect,
    ];

    pub fn catalogue() -> Vec<Entry> {
        Self::ALL
            .into_iter()
            .map(|scenario| Entry {
                scenario,
                title: scenario.title(),
            })
            .collect()
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::NewAck => "New order is acknowledged",
            Self::FullFill => "Acknowledged order fills in one execution",
            Self::PartialFills => "Three fills complete the order",
            Self::VenueReject => "Venue rejects the new order",
            Self::Cancel => "Client cancels an open order",
            Self::CancelAfterPartial => "Client cancels a partially filled order",
            Self::CancelReject => "Venue rejects a cancel and the order stays live",
            Self::CancelTooLate => "Cancel of a filled order is rejected",
            Self::Replace => "Client raises the order quantity",
            Self::ReplaceAfterPartial => "Client reprices a partially filled order",
            Self::ReplaceReject => "Venue rejects a replace and the order keeps its terms",
            Self::FillWhileCancelPending => "Fill arrives while a cancel is pending",
            Self::FillWhileReplacePending => "Fill arrives while a replace is pending",
            Self::UnsolicitedCancel => "Venue cancels a partially filled order",
            Self::DoneForDay => "Venue ends a partially filled order for the day",
            Self::Expire => "Venue expires an open order",
            Self::Restate => "Venue restates the order quantity",
            Self::TradeBust => "Venue busts the second of two fills",
            Self::TradeCorrect => "Venue corrects the price of a fill",
        }
    }

    #[allow(clippy::too_many_lines)] // One script for each scenario.
    pub(super) fn steps(self) -> &'static [Step] {
        match self {
            Self::NewAck => &[C(New), V(Ack)],
            Self::FullFill => &[C(New), V(Ack), V(Fill(Rest))],
            Self::PartialFills => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(3))),
                V(Fill(Rest)),
            ],
            Self::VenueReject => &[C(New), V(Reject)],
            Self::Cancel => &[C(New), V(Ack), C(Cancel), V(PendingCancel), V(Canceled)],
            Self::CancelAfterPartial => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                C(Cancel),
                V(PendingCancel),
                V(Canceled),
            ],
            Self::CancelReject => &[C(New), V(Ack), C(Cancel), V(CancelReject), V(Fill(Rest))],
            Self::CancelTooLate => &[C(New), V(Ack), V(Fill(Rest)), C(Cancel), V(CancelReject)],
            Self::Replace => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Replaced),
            ],
            Self::ReplaceAfterPartial => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                C(ReplacePrice),
                V(PendingReplace),
                V(Replaced),
                V(Fill(Rest)),
            ],
            Self::ReplaceReject => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(ReplaceReject),
                V(Fill(Rest)),
            ],
            Self::FillWhileCancelPending => &[
                C(New),
                V(Ack),
                C(Cancel),
                V(PendingCancel),
                V(Fill(Tenths(4))),
                V(Canceled),
            ],
            Self::FillWhileReplacePending => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Fill(Tenths(4))),
                V(Replaced),
            ],
            Self::UnsolicitedCancel => &[C(New), V(Ack), V(Fill(Tenths(4))), V(UnsolicitedCancel)],
            Self::DoneForDay => &[C(New), V(Ack), V(Fill(Tenths(4))), V(DoneForDay)],
            Self::Expire => &[C(New), V(Ack), V(Expire)],
            Self::Restate => &[C(New), V(Ack), V(Restate)],
            Self::TradeBust => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(2))),
                V(Bust),
            ],
            Self::TradeCorrect => &[C(New), V(Ack), V(Fill(Tenths(5))), V(Correct)],
        }
    }
}
