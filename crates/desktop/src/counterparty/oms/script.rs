use serde::{Deserialize, Serialize};

/// A client request. Each one must reach the venue leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
    New,
    Cancel,
    /// Raise the quantity by half.
    ReplaceQty,
    /// Reduce the quantity to six tenths of the current quantity.
    ReplaceQtyDown,
    /// Reduce the quantity to match current CumQty (completes the order).
    ReplaceQtyToCum,
    /// Reduce the quantity to half of the current CumQty.
    ReplaceQtyBelowCum,
    /// Raise the limit price (and stop price if present) by one tick.
    ReplacePrice,
    /// Raise both the quantity by half and the limit price by one tick.
    ReplacePriceAndQty,
    /// OrderStatusRequest (35=H).
    Status,
    /// OrderMassCancelRequest (35=q).
    MassCancel,
}

/// A fill size as tenths of the current order quantity, or the remainder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Tenths(u64),
    Rest,
    /// The remainder and this many tenths more.
    Over(u64),
}

/// A venue reply. The client leg must receive its mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reply {
    PendingNew,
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
    Stopped,
    Suspended,
    Calculated,
    /// Lower the quantity to eight tenths.
    Restate,
    /// Bust the last fill.
    Bust,
    /// Raise the price of the last fill by one tick.
    Correct,
    /// ExecutionReport status reply (150=I in 4.3/4.4, 20=3 in 4.2).
    StatusReport,
    /// BusinessMessageReject (35=j).
    BusinessReject,
    /// OrderMassCancelReport (35=r).
    MassCancelAck,
}

/// A client request that the OMS cannot carry out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Bad {
    /// Another new order with the ClOrdID of the last one.
    SameId,
    ZeroQty,
    NoSide,
    /// An OrdType that no FIX version defines.
    OrdType,
    OffTick,
    OffLot,
    /// A new order for the instrument that the profile names for this scenario.
    Instrument,
    /// A cancel or a replace of an order that the OMS never got.
    Unknown(Request),
    /// A request that the state of the order does not allow.
    State(Request),
}

/// A venue report that is wrong or comes at the wrong time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Odd {
    /// The last fill again with the same ExecID, and with PossResend (97=Y) or without it.
    Repeat {
        resend: bool,
    },
    /// A real trade that does not fit the order: too large, or after the order was closed.
    Trade(Part),
    /// A real trade with wrong CumQty, LeavesQty and AvgPx.
    WrongTotals(Part),
    /// Busts the trade of the last odd report.
    Undo,
    /// A New report with the state from before the first fill.
    LateAck,
    /// A fill of an order that nobody sent.
    UnknownOrder,
    /// A cancel reject for a request that nobody sent.
    UnknownCancelReject,
    BustUnknown,
    CorrectUnknown,
    /// Busts the last fill, which is already busted, with a new ExecID.
    BustAgain,
    CorrectBusted,
    /// The client sent an order again. [`Step::ResendNew`] makes it.
    OrderCopy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Client(Request),
    Venue(Reply),
    /// A new order with PossResend (97=Y) that the OMS did not get before.
    ResentNew,
    /// The last new order again with PossResend (97=Y). The OMS can answer or stay silent.
    ResendNew,
    /// A request that must get a refusal.
    Bad(Bad),
    /// The OMS can hold a second request until the first one ends. Now it must get its answer.
    Answer,
    /// A report that the client need not get. The next step shows that the OMS has read it.
    Odd(Odd),
    /// Start another order.
    Fresh,
}

impl Step {
    pub const fn is_faulty(self) -> bool {
        matches!(
            self,
            Self::ResentNew | Self::ResendNew | Self::Bad(_) | Self::Odd(_)
        )
    }
}

/// Order shape used by a scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OrderSpec {
    pub ord_type: &'static str,
    pub tif: &'static str,
    pub multileg: bool,
}

impl OrderSpec {
    const LIMIT_DAY: Self = Self {
        ord_type: "2",
        tif: "0",
        multileg: false,
    };
}

/// Scenarios that a test profile can configure together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioGroup {
    Entry,
    Terms,
    Cancel,
    Replace,
    Race,
    VenueEvent,
    TradeChange,
    Query,
    Multileg,
    ClientFault,
    VenueFault,
}

impl ScenarioGroup {
    pub const ALL: [Self; 11] = [
        Self::Entry,
        Self::Terms,
        Self::Cancel,
        Self::Replace,
        Self::Race,
        Self::VenueEvent,
        Self::TradeChange,
        Self::Query,
        Self::Multileg,
        Self::ClientFault,
        Self::VenueFault,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Entry => "New orders and fills",
            Self::Terms => "Order types and TimeInForce",
            Self::Cancel => "Cancels",
            Self::Replace => "Replaces",
            Self::Race => "Fills during a pending request",
            Self::VenueEvent => "Unsolicited venue events",
            Self::TradeChange => "Trade busts and corrections",
            Self::Query => "Status and business rejects",
            Self::Multileg => "Multileg orders",
            Self::ClientFault => "Faulty client requests",
            Self::VenueFault => "Faulty venue reports",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    NewAck,
    FullFill,
    PartialFills,
    DirectFill,
    PendingNewAck,
    VenueReject,
    PendingNewReject,
    MarketOrder,
    StopOrder,
    StopLimitOrder,
    IocPartialCancel,
    FokFill,
    FokKill,
    GtcOrder,
    GtdOrder,
    Cancel,
    CancelDirect,
    CancelAfterPartial,
    CancelReject,
    CancelTooLate,
    Replace,
    ReplaceDirect,
    ReplaceQtyDown,
    ReplaceQtyToCumFill,
    ReplaceAfterPartial,
    ReplacePriceAndQty,
    ChainedReplaces,
    ReplaceReject,
    ReplaceTooLate,
    FillWhileCancelPending,
    FullFillWhileCancelPending,
    FillWhileReplacePending,
    FullFillWhileReplacePending,
    UnsolicitedCancel,
    DoneForDay,
    Expire,
    Restate,
    StoppedOrder,
    SuspendedOrder,
    CalculatedOrder,
    TradeBust,
    TradeBustFullFill,
    TradeCorrect,
    TradeCorrectFullFill,
    OrderStatus,
    BusinessReject,
    OrderMassCancel,
    MultilegNewAck,
    MultilegReplace,
    DuplicateIdOpen,
    DuplicateIdClosed,
    ResentNewOrder,
    ResentKnownOrder,
    ZeroQuantity,
    MissingSide,
    UnknownOrdType,
    OffTickPrice,
    OffLotQuantity,
    RestrictedInstrument,
    UnknownInstrument,
    CancelUnknownOrder,
    ReplaceUnknownOrder,
    CancelCanceledOrder,
    ReplaceCanceledOrder,
    CancelRejectedOrder,
    ReplaceRejectedOrder,
    CancelWhileReplacePending,
    ReplaceWhileCancelPending,
    ReplaceBelowCumQty,
    RepeatedFill,
    RepeatedFillPossResend,
    Overfill,
    FillAfterCancel,
    FillAfterReject,
    FillAfterExpire,
    LateAck,
    LateAckFilled,
    UnknownOrderFill,
    WrongTotals,
    BustUnknownFill,
    CorrectUnknownFill,
    BustBustedFill,
    CorrectBustedFill,
    UnknownCancelReject,
}

use Bad::{Instrument, NoSide, OffLot, OffTick, SameId, State, Unknown, ZeroQty};
use Odd::{
    BustAgain, BustUnknown, CorrectBusted, CorrectUnknown, Repeat, Trade, Undo, UnknownOrder,
};
use Part::{Over, Rest, Tenths};
use Reply::{
    Ack, BusinessReject as VBusReject, Bust, Calculated, CancelReject, Canceled, Correct,
    DoneForDay, Expire, Fill, MassCancelAck, PendingCancel, PendingNew, PendingReplace, Reject,
    ReplaceReject, Replaced, Restate, StatusReport, Stopped, Suspended, UnsolicitedCancel,
};
use Request::{
    Cancel, MassCancel, New, ReplacePrice, ReplacePriceAndQty, ReplaceQty, ReplaceQtyBelowCum,
    ReplaceQtyDown, ReplaceQtyToCum, Status,
};
use Step::{Answer, Bad as B, Client as C, Fresh, Odd as O, ResendNew, ResentNew, Venue as V};

#[derive(Debug, Serialize)]
pub struct Entry {
    pub scenario: Scenario,
    pub group: ScenarioGroup,
    pub title: &'static str,
}

impl Scenario {
    pub const ALL: [Self; 84] = [
        Self::NewAck,
        Self::FullFill,
        Self::PartialFills,
        Self::DirectFill,
        Self::PendingNewAck,
        Self::VenueReject,
        Self::PendingNewReject,
        Self::MarketOrder,
        Self::StopOrder,
        Self::StopLimitOrder,
        Self::IocPartialCancel,
        Self::FokFill,
        Self::FokKill,
        Self::GtcOrder,
        Self::GtdOrder,
        Self::Cancel,
        Self::CancelDirect,
        Self::CancelAfterPartial,
        Self::CancelReject,
        Self::CancelTooLate,
        Self::Replace,
        Self::ReplaceDirect,
        Self::ReplaceQtyDown,
        Self::ReplaceQtyToCumFill,
        Self::ReplaceAfterPartial,
        Self::ReplacePriceAndQty,
        Self::ChainedReplaces,
        Self::ReplaceReject,
        Self::ReplaceTooLate,
        Self::FillWhileCancelPending,
        Self::FullFillWhileCancelPending,
        Self::FillWhileReplacePending,
        Self::FullFillWhileReplacePending,
        Self::UnsolicitedCancel,
        Self::DoneForDay,
        Self::Expire,
        Self::Restate,
        Self::StoppedOrder,
        Self::SuspendedOrder,
        Self::CalculatedOrder,
        Self::TradeBust,
        Self::TradeBustFullFill,
        Self::TradeCorrect,
        Self::TradeCorrectFullFill,
        Self::OrderStatus,
        Self::BusinessReject,
        Self::OrderMassCancel,
        Self::MultilegNewAck,
        Self::MultilegReplace,
        Self::DuplicateIdOpen,
        Self::DuplicateIdClosed,
        Self::ResentNewOrder,
        Self::ResentKnownOrder,
        Self::ZeroQuantity,
        Self::MissingSide,
        Self::UnknownOrdType,
        Self::OffTickPrice,
        Self::OffLotQuantity,
        Self::RestrictedInstrument,
        Self::UnknownInstrument,
        Self::CancelUnknownOrder,
        Self::ReplaceUnknownOrder,
        Self::CancelCanceledOrder,
        Self::ReplaceCanceledOrder,
        Self::CancelRejectedOrder,
        Self::ReplaceRejectedOrder,
        Self::CancelWhileReplacePending,
        Self::ReplaceWhileCancelPending,
        Self::ReplaceBelowCumQty,
        Self::RepeatedFill,
        Self::RepeatedFillPossResend,
        Self::Overfill,
        Self::FillAfterCancel,
        Self::FillAfterReject,
        Self::FillAfterExpire,
        Self::LateAck,
        Self::LateAckFilled,
        Self::UnknownOrderFill,
        Self::WrongTotals,
        Self::BustUnknownFill,
        Self::CorrectUnknownFill,
        Self::BustBustedFill,
        Self::CorrectBustedFill,
        Self::UnknownCancelReject,
    ];

    pub fn catalogue() -> Vec<Entry> {
        Self::ALL
            .into_iter()
            .map(|scenario| Entry {
                scenario,
                group: scenario.group(),
                title: scenario.title(),
            })
            .collect()
    }

    #[allow(clippy::too_many_lines)] // One line for each scenario.
    pub const fn group(self) -> ScenarioGroup {
        match self {
            Self::NewAck
            | Self::FullFill
            | Self::PartialFills
            | Self::DirectFill
            | Self::PendingNewAck
            | Self::VenueReject
            | Self::PendingNewReject => ScenarioGroup::Entry,
            Self::MarketOrder
            | Self::StopOrder
            | Self::StopLimitOrder
            | Self::IocPartialCancel
            | Self::FokFill
            | Self::FokKill
            | Self::GtcOrder
            | Self::GtdOrder => ScenarioGroup::Terms,
            Self::Cancel
            | Self::CancelDirect
            | Self::CancelAfterPartial
            | Self::CancelReject
            | Self::CancelTooLate
            | Self::OrderMassCancel => ScenarioGroup::Cancel,
            Self::Replace
            | Self::ReplaceDirect
            | Self::ReplaceQtyDown
            | Self::ReplaceQtyToCumFill
            | Self::ReplaceAfterPartial
            | Self::ReplacePriceAndQty
            | Self::ChainedReplaces
            | Self::ReplaceReject
            | Self::ReplaceTooLate => ScenarioGroup::Replace,
            Self::FillWhileCancelPending
            | Self::FullFillWhileCancelPending
            | Self::FillWhileReplacePending
            | Self::FullFillWhileReplacePending => ScenarioGroup::Race,
            Self::UnsolicitedCancel
            | Self::DoneForDay
            | Self::Expire
            | Self::Restate
            | Self::StoppedOrder
            | Self::SuspendedOrder
            | Self::CalculatedOrder => ScenarioGroup::VenueEvent,
            Self::TradeBust
            | Self::TradeBustFullFill
            | Self::TradeCorrect
            | Self::TradeCorrectFullFill => ScenarioGroup::TradeChange,
            Self::OrderStatus | Self::BusinessReject => ScenarioGroup::Query,
            Self::MultilegNewAck | Self::MultilegReplace => ScenarioGroup::Multileg,
            Self::DuplicateIdOpen
            | Self::DuplicateIdClosed
            | Self::ResentNewOrder
            | Self::ResentKnownOrder
            | Self::ZeroQuantity
            | Self::MissingSide
            | Self::UnknownOrdType
            | Self::OffTickPrice
            | Self::OffLotQuantity
            | Self::RestrictedInstrument
            | Self::UnknownInstrument
            | Self::CancelUnknownOrder
            | Self::ReplaceUnknownOrder
            | Self::CancelCanceledOrder
            | Self::ReplaceCanceledOrder
            | Self::CancelRejectedOrder
            | Self::ReplaceRejectedOrder
            | Self::CancelWhileReplacePending
            | Self::ReplaceWhileCancelPending
            | Self::ReplaceBelowCumQty => ScenarioGroup::ClientFault,
            Self::RepeatedFill
            | Self::RepeatedFillPossResend
            | Self::Overfill
            | Self::FillAfterCancel
            | Self::FillAfterReject
            | Self::FillAfterExpire
            | Self::LateAck
            | Self::LateAckFilled
            | Self::UnknownOrderFill
            | Self::WrongTotals
            | Self::BustUnknownFill
            | Self::CorrectUnknownFill
            | Self::BustBustedFill
            | Self::CorrectBustedFill
            | Self::UnknownCancelReject => ScenarioGroup::VenueFault,
        }
    }

    /// FIXTester sends wrong messages on purpose.
    pub const fn is_faulty(self) -> bool {
        matches!(
            self.group(),
            ScenarioGroup::ClientFault | ScenarioGroup::VenueFault
        )
    }

    pub const fn requires_fix43(self) -> bool {
        matches!(
            self,
            Self::OrderMassCancel | Self::MultilegNewAck | Self::MultilegReplace
        )
    }

    pub(super) const fn spec(self) -> OrderSpec {
        match self {
            Self::MarketOrder => OrderSpec {
                ord_type: "1",
                tif: "0",
                multileg: false,
            },
            Self::StopOrder => OrderSpec {
                ord_type: "3",
                tif: "0",
                multileg: false,
            },
            Self::StopLimitOrder => OrderSpec {
                ord_type: "4",
                tif: "0",
                multileg: false,
            },
            Self::IocPartialCancel => OrderSpec {
                ord_type: "2",
                tif: "3",
                multileg: false,
            },
            Self::FokFill | Self::FokKill => OrderSpec {
                ord_type: "2",
                tif: "4",
                multileg: false,
            },
            Self::GtcOrder => OrderSpec {
                ord_type: "2",
                tif: "1",
                multileg: false,
            },
            Self::GtdOrder => OrderSpec {
                ord_type: "2",
                tif: "6",
                multileg: false,
            },
            Self::MultilegNewAck | Self::MultilegReplace => OrderSpec {
                ord_type: "2",
                tif: "0",
                multileg: true,
            },
            _ => OrderSpec::LIMIT_DAY,
        }
    }

    #[allow(clippy::too_many_lines)] // One title for each scenario.
    pub fn title(self) -> &'static str {
        match self {
            Self::NewAck => "New order is acknowledged",
            Self::FullFill => "Acknowledged order fills in one execution",
            Self::PartialFills => "Three fills complete the order",
            Self::DirectFill => "Immediate fill without a separate acknowledgement",
            Self::PendingNewAck => "Venue sends Pending New before acknowledging",
            Self::VenueReject => "Venue rejects the new order",
            Self::PendingNewReject => "Venue sends Pending New before rejecting",
            Self::MarketOrder => "Market order (40=1) fills without limit price",
            Self::StopOrder => "Stop order (40=3, 99=StopPx) triggers and fills",
            Self::StopLimitOrder => "Stop-Limit order (40=4, 44+99) replaces and fills",
            Self::IocPartialCancel => "IOC order (59=3) partially fills and cancels rest",
            Self::FokFill => "FOK order (59=4) fills in full",
            Self::FokKill => "FOK order (59=4) is canceled unfilled",
            Self::GtcOrder => "GTC order (59=1) partially fills and ends for day",
            Self::GtdOrder => "GTD order (59=6, 432=ExpireDate) expires unfilled",
            Self::Cancel => "Client cancels an open order",
            Self::CancelDirect => "Venue cancels an open order without Pending Cancel",
            Self::CancelAfterPartial => "Client cancels a partially filled order",
            Self::CancelReject => "Venue rejects a cancel and the order stays live",
            Self::CancelTooLate => "Cancel of a filled order is rejected",
            Self::Replace => "Client raises the order quantity",
            Self::ReplaceDirect => "Venue replaces an order without Pending Replace",
            Self::ReplaceQtyDown => "Client reduces quantity on a partially filled order",
            Self::ReplaceQtyToCumFill => "Replace quantity down to CumQty completes the order",
            Self::ReplaceAfterPartial => "Client reprices a partially filled order",
            Self::ReplacePriceAndQty => "Client changes both price and quantity in one replace",
            Self::ChainedReplaces => "Two sequential replaces followed by cancel",
            Self::ReplaceReject => "Venue rejects a replace and the order keeps its terms",
            Self::ReplaceTooLate => "Replace of a filled order is rejected",
            Self::FillWhileCancelPending => "Fill arrives while a cancel is pending",
            Self::FullFillWhileCancelPending => "Full fill while cancel pending rejects cancel",
            Self::FillWhileReplacePending => "Fill arrives while a replace is pending",
            Self::FullFillWhileReplacePending => "Full fill while replace pending rejects replace",
            Self::UnsolicitedCancel => "Venue cancels a partially filled order",
            Self::DoneForDay => "Venue ends a partially filled order for the day",
            Self::Expire => "Venue expires an open order",
            Self::Restate => "Venue restates the order quantity",
            Self::StoppedOrder => "Venue reports order Stopped (39=7) then fills",
            Self::SuspendedOrder => "Venue reports order Suspended (39=9) then cancels",
            Self::CalculatedOrder => "Venue reports Calculated (39=B) after full fill",
            Self::TradeBust => "Venue busts the second of two fills",
            Self::TradeBustFullFill => "Venue busts a full fill and reopens the order",
            Self::TradeCorrect => "Venue corrects the price of a fill",
            Self::TradeCorrectFullFill => "Venue corrects the price of a full fill",
            Self::OrderStatus => "OrderStatusRequest (35=H) returns execution status",
            Self::BusinessReject => "Venue replies with BusinessMessageReject (35=j)",
            Self::OrderMassCancel => "OrderMassCancelRequest (35=q) cancels an open order",
            Self::MultilegNewAck => "NewOrderMultileg (35=AB) is acknowledged",
            Self::MultilegReplace => "MultilegOrderCancelReplace (35=AC) replaces legs",
            Self::DuplicateIdOpen => "New order reuses the ClOrdID of an open order",
            Self::DuplicateIdClosed => "New order reuses the ClOrdID of a filled order",
            Self::ResentNewOrder => "PossResend order (97=Y) that the OMS did not get before",
            Self::ResentKnownOrder => "PossResend order (97=Y) that the OMS already has",
            Self::ZeroQuantity => "New order with OrderQty 0",
            Self::MissingSide => "New order without Side (54)",
            Self::UnknownOrdType => "New order with an undefined OrdType (40=Z)",
            Self::OffTickPrice => "New order with a price between two ticks",
            Self::OffLotQuantity => "New order with a part of a lot",
            Self::RestrictedInstrument => "New order for the restricted instrument",
            Self::UnknownInstrument => "New order for the unknown instrument",
            Self::CancelUnknownOrder => "Cancel of an order that the OMS never got",
            Self::ReplaceUnknownOrder => "Replace of an order that the OMS never got",
            Self::CancelCanceledOrder => "Cancel of a canceled order",
            Self::ReplaceCanceledOrder => "Replace of a canceled order",
            Self::CancelRejectedOrder => "Cancel of a rejected order",
            Self::ReplaceRejectedOrder => "Replace of a rejected order",
            Self::CancelWhileReplacePending => "Cancel while a replace is pending",
            Self::ReplaceWhileCancelPending => "Replace while a cancel is pending",
            Self::ReplaceBelowCumQty => "Replace to a quantity below CumQty",
            Self::RepeatedFill => "Venue repeats a fill with the same ExecID",
            Self::RepeatedFillPossResend => "Venue repeats a fill with PossResend (97=Y)",
            Self::Overfill => "Venue fills more than LeavesQty, then busts it",
            Self::FillAfterCancel => "Fill arrives after the order was canceled",
            Self::FillAfterReject => "Fill arrives after the order was rejected",
            Self::FillAfterExpire => "Fill arrives after the order expired",
            Self::LateAck => "Fill arrives before the acknowledgement",
            Self::LateAckFilled => "Full fill arrives before the acknowledgement",
            Self::UnknownOrderFill => "Venue fills an order that nobody sent",
            Self::WrongTotals => "Fill with wrong CumQty, LeavesQty and AvgPx",
            Self::BustUnknownFill => "Venue busts an execution that it never sent",
            Self::CorrectUnknownFill => "Venue corrects an execution that it never sent",
            Self::BustBustedFill => "Venue busts the same fill twice",
            Self::CorrectBustedFill => "Venue corrects a fill that it already busted",
            Self::UnknownCancelReject => "Venue rejects a cancel that nobody sent",
        }
    }

    #[allow(clippy::too_many_lines)] // One script for each scenario.
    pub(super) fn steps(self) -> &'static [Step] {
        match self {
            Self::NewAck | Self::MultilegNewAck => &[C(New), V(Ack)],
            Self::FullFill | Self::MarketOrder | Self::StopOrder | Self::FokFill => {
                &[C(New), V(Ack), V(Fill(Rest))]
            }
            Self::PartialFills => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(3))),
                V(Fill(Rest)),
            ],
            Self::DirectFill => &[C(New), V(Fill(Rest))],
            Self::PendingNewAck => &[C(New), V(PendingNew), V(Ack)],
            Self::VenueReject => &[C(New), V(Reject)],
            Self::PendingNewReject => &[C(New), V(PendingNew), V(Reject)],
            Self::StopLimitOrder => &[
                C(New),
                V(Ack),
                C(ReplacePrice),
                V(PendingReplace),
                V(Replaced),
                V(Fill(Rest)),
            ],
            Self::IocPartialCancel | Self::UnsolicitedCancel => {
                &[C(New), V(Ack), V(Fill(Tenths(4))), V(UnsolicitedCancel)]
            }
            Self::FokKill => &[C(New), V(Ack), V(UnsolicitedCancel)],
            Self::GtcOrder | Self::DoneForDay => {
                &[C(New), V(Ack), V(Fill(Tenths(4))), V(DoneForDay)]
            }
            Self::GtdOrder | Self::Expire => &[C(New), V(Ack), V(Expire)],
            Self::Cancel => &[C(New), V(Ack), C(Cancel), V(PendingCancel), V(Canceled)],
            Self::CancelDirect => &[C(New), V(Ack), C(Cancel), V(Canceled)],
            Self::CancelAfterPartial => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                C(Cancel),
                V(PendingCancel),
                V(Canceled),
            ],
            Self::CancelReject => &[C(New), V(Ack), C(Cancel), V(CancelReject), V(Fill(Rest))],
            Self::CancelTooLate => &[C(New), V(Ack), V(Fill(Rest)), B(State(Cancel))],
            Self::Replace | Self::MultilegReplace => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Replaced),
            ],
            Self::ReplaceDirect => &[C(New), V(Ack), C(ReplaceQty), V(Replaced)],
            Self::ReplaceQtyDown => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                C(ReplaceQtyDown),
                V(PendingReplace),
                V(Replaced),
                V(Fill(Rest)),
            ],
            Self::ReplaceQtyToCumFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                C(ReplaceQtyToCum),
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
            Self::ReplacePriceAndQty => &[
                C(New),
                V(Ack),
                C(ReplacePriceAndQty),
                V(PendingReplace),
                V(Replaced),
                V(Fill(Rest)),
            ],
            Self::ChainedReplaces => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Replaced),
                C(ReplacePrice),
                V(PendingReplace),
                V(Replaced),
                C(Cancel),
                V(PendingCancel),
                V(Canceled),
            ],
            Self::ReplaceReject => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(ReplaceReject),
                V(Fill(Rest)),
            ],
            Self::ReplaceTooLate => &[C(New), V(Ack), V(Fill(Rest)), B(State(ReplaceQty))],
            Self::FillWhileCancelPending => &[
                C(New),
                V(Ack),
                C(Cancel),
                V(PendingCancel),
                V(Fill(Tenths(4))),
                V(Canceled),
            ],
            Self::FullFillWhileCancelPending => &[
                C(New),
                V(Ack),
                C(Cancel),
                V(PendingCancel),
                V(Fill(Rest)),
                V(CancelReject),
            ],
            Self::FillWhileReplacePending => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Fill(Tenths(4))),
                V(Replaced),
            ],
            Self::FullFillWhileReplacePending => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                V(PendingReplace),
                V(Fill(Rest)),
                V(ReplaceReject),
            ],
            Self::Restate => &[C(New), V(Ack), V(Restate)],
            Self::StoppedOrder => &[C(New), V(Ack), V(Stopped), V(Fill(Rest))],
            Self::SuspendedOrder => &[C(New), V(Ack), V(Suspended), V(UnsolicitedCancel)],
            Self::CalculatedOrder => &[C(New), V(Ack), V(Fill(Rest)), V(Calculated)],
            Self::TradeBust => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(2))),
                V(Bust),
            ],
            Self::TradeBustFullFill => &[C(New), V(Ack), V(Fill(Rest)), V(Bust)],
            Self::TradeCorrect => &[C(New), V(Ack), V(Fill(Tenths(5))), V(Correct)],
            Self::TradeCorrectFullFill => &[C(New), V(Ack), V(Fill(Rest)), V(Correct)],
            Self::OrderStatus => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                C(Status),
                V(StatusReport),
            ],
            Self::BusinessReject => &[C(New), V(VBusReject)],
            Self::OrderMassCancel => &[
                C(New),
                V(Ack),
                C(MassCancel),
                V(MassCancelAck),
                V(UnsolicitedCancel),
            ],
            Self::DuplicateIdOpen => &[C(New), V(Ack), B(SameId), V(Fill(Rest))],
            Self::DuplicateIdClosed => &[C(New), V(Ack), V(Fill(Rest)), B(SameId)],
            Self::ResentNewOrder => &[ResentNew, V(Ack), V(Fill(Rest))],
            Self::ResentKnownOrder => &[
                C(New),
                V(Ack),
                ResendNew,
                V(Fill(Rest)),
                Fresh,
                C(New),
                V(Ack),
                V(Fill(Rest)),
            ],
            Self::ZeroQuantity => &[B(ZeroQty), C(New), V(Ack), V(Fill(Rest))],
            Self::MissingSide => &[B(NoSide), C(New), V(Ack), V(Fill(Rest))],
            Self::UnknownOrdType => &[B(Bad::OrdType), C(New), V(Ack), V(Fill(Rest))],
            Self::OffTickPrice => &[B(OffTick), C(New), V(Ack), V(Fill(Rest))],
            Self::OffLotQuantity => &[B(OffLot), C(New), V(Ack), V(Fill(Rest))],
            Self::RestrictedInstrument | Self::UnknownInstrument => {
                &[B(Instrument), C(New), V(Ack), V(Fill(Rest))]
            }
            Self::CancelUnknownOrder => &[B(Unknown(Cancel)), C(New), V(Ack), V(Fill(Rest))],
            Self::ReplaceUnknownOrder => &[B(Unknown(ReplaceQty)), C(New), V(Ack), V(Fill(Rest))],
            Self::CancelCanceledOrder => {
                &[C(New), V(Ack), C(Cancel), V(Canceled), B(State(Cancel))]
            }
            Self::ReplaceCanceledOrder => {
                &[C(New), V(Ack), C(Cancel), V(Canceled), B(State(ReplaceQty))]
            }
            Self::CancelRejectedOrder => &[C(New), V(Reject), B(State(Cancel))],
            Self::ReplaceRejectedOrder => &[C(New), V(Reject), B(State(ReplaceQty))],
            Self::CancelWhileReplacePending => &[
                C(New),
                V(Ack),
                C(ReplaceQty),
                B(State(Cancel)),
                V(Replaced),
                Answer,
                V(Fill(Rest)),
            ],
            Self::ReplaceWhileCancelPending => &[
                C(New),
                V(Ack),
                C(Cancel),
                B(State(ReplaceQty)),
                V(Canceled),
                Answer,
            ],
            Self::ReplaceBelowCumQty => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                B(State(ReplaceQtyBelowCum)),
                V(Fill(Tenths(3))),
                V(Fill(Rest)),
            ],
            Self::RepeatedFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(Repeat { resend: false }),
                V(Fill(Rest)),
            ],
            Self::RepeatedFillPossResend => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(Repeat { resend: true }),
                V(Fill(Rest)),
            ],
            Self::Overfill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(Trade(Over(2))),
                O(Undo),
                V(Fill(Rest)),
            ],
            Self::FillAfterCancel => &[
                C(New),
                V(Ack),
                C(Cancel),
                V(Canceled),
                O(Trade(Tenths(4))),
                Fresh,
                C(New),
                V(Ack),
                V(Fill(Rest)),
            ],
            Self::FillAfterReject => &[
                C(New),
                V(Reject),
                O(Trade(Tenths(4))),
                Fresh,
                C(New),
                V(Ack),
                V(Fill(Rest)),
            ],
            Self::FillAfterExpire => &[
                C(New),
                V(Ack),
                V(Expire),
                O(Trade(Tenths(4))),
                Fresh,
                C(New),
                V(Ack),
                V(Fill(Rest)),
            ],
            Self::LateAck => &[C(New), V(Fill(Tenths(4))), O(Odd::LateAck), V(Fill(Rest))],
            Self::LateAckFilled => &[
                C(New),
                V(Fill(Rest)),
                O(Odd::LateAck),
                Fresh,
                C(New),
                V(Ack),
                V(Fill(Rest)),
            ],
            Self::UnknownOrderFill => &[C(New), V(Ack), O(UnknownOrder), V(Fill(Rest))],
            Self::WrongTotals => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(Odd::WrongTotals(Tenths(3))),
                O(Undo),
                V(Fill(Rest)),
            ],
            Self::BustUnknownFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(BustUnknown),
                V(Fill(Rest)),
            ],
            Self::CorrectUnknownFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(4))),
                O(CorrectUnknown),
                V(Fill(Rest)),
            ],
            Self::BustBustedFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(2))),
                V(Bust),
                O(BustAgain),
                V(Fill(Rest)),
            ],
            Self::CorrectBustedFill => &[
                C(New),
                V(Ack),
                V(Fill(Tenths(3))),
                V(Fill(Tenths(2))),
                V(Bust),
                O(CorrectBusted),
                V(Fill(Rest)),
            ],
            Self::UnknownCancelReject => {
                &[C(New), V(Ack), O(Odd::UnknownCancelReject), V(Fill(Rest))]
            }
        }
    }
}
