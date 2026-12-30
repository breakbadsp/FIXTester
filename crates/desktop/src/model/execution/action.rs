use fix_dict::Version;

use crate::status::Tone;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionGroup {
    Common,
    Replace,
    Cancel,
    Lifecycle,
    Adjustment,
}

impl ActionGroup {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Replace => "replace",
            Self::Cancel => "cancel",
            Self::Lifecycle => "lifecycle",
            Self::Adjustment => "adjustment",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Common => "Order",
            Self::Replace => "Replace",
            Self::Cancel => "Cancel",
            Self::Lifecycle => "Lifecycle",
            Self::Adjustment => "Trade",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Acknowledge,
    PartialFill,
    FullFill,
    Reject,
    PendingNew,
    PendingCancel,
    Cancel,
    PendingReplace,
    Replace,
    RejectCancel,
    RejectReplace,
    Status,
    Expire,
    DoneForDay,
    Stopped,
    Suspended,
    Calculated,
    Restate,
    Correct,
    Bust,
}

use Action::{
    Acknowledge, Bust, Calculated, Cancel, Correct, DoneForDay, Expire, FullFill, PartialFill,
    PendingCancel, PendingNew, PendingReplace, Reject, RejectCancel, RejectReplace, Replace,
    Restate, Status, Stopped, Suspended,
};

pub(super) const ORDER: &[Action] = &[
    Acknowledge,
    PartialFill,
    FullFill,
    Reject,
    PendingNew,
    Cancel,
    Status,
    Expire,
    DoneForDay,
    Stopped,
    Suspended,
    Calculated,
    Restate,
    Correct,
    Bust,
];

/// Every execution action in toolbar display order (primary groups first, then secondary).
pub const ALL: &[Action] = &[
    Acknowledge,
    PartialFill,
    FullFill,
    Reject,
    Replace,
    RejectReplace,
    PendingReplace,
    Cancel,
    RejectCancel,
    PendingCancel,
    PendingNew,
    Status,
    Expire,
    DoneForDay,
    Stopped,
    Suspended,
    Calculated,
    Restate,
    Correct,
    Bust,
];
pub(super) const CANCEL: &[Action] = &[Cancel, RejectCancel, PendingCancel];
pub(super) const REPLACE: &[Action] = &[Replace, RejectReplace, PendingReplace];
pub(super) const TRADE: &[Action] = &[Correct, Bust];

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Acknowledge => "Acknowledge",
            PartialFill => "Partial fill",
            FullFill => "Full fill",
            Reject => "Reject order",
            PendingNew => "Pending new",
            PendingCancel => "Pending cancel",
            Cancel => "Cancel order",
            PendingReplace => "Pending replace",
            Replace => "Replace order",
            RejectCancel => "Reject cancel request",
            RejectReplace => "Reject replace request",
            Status => "Order status",
            Expire => "Expire",
            DoneForDay => "Done for day",
            Stopped => "Stopped",
            Suspended => "Suspended",
            Calculated => "Calculated",
            Restate => "Restate",
            Correct => "Trade correction",
            Bust => "Trade bust",
        }
    }

    /// Compact button caption for the horizontal receiver toolbar.
    pub const fn short_label(self) -> &'static str {
        match self {
            Acknowledge => "Ack",
            PartialFill => "Part",
            FullFill => "Fill",
            Reject => "Reject",
            Replace => "RPLD",
            RejectReplace => "Rej Rpl",
            PendingReplace => "Pend Rpl",
            Cancel => "CXLD",
            RejectCancel => "Rej Cxl",
            PendingCancel => "Pend Cxl",
            PendingNew => "Pend New",
            Status => "Status",
            Expire => "Expire",
            DoneForDay => "Done",
            Stopped => "Stopped",
            Suspended => "Suspend",
            Calculated => "Calc",
            Restate => "Restate",
            Correct => "Correct",
            Bust => "Bust",
        }
    }

    /// Semantic tone shared by Desktop and Web toolbar buttons.
    pub const fn tone(self) -> Tone {
        match self {
            Acknowledge | Replace => Tone::Positive,
            FullFill => Tone::Accent,
            PartialFill | Status | Restate => Tone::Info,
            Cancel | PendingNew | PendingReplace | PendingCancel | Expire | Suspended | Correct => {
                Tone::Warning
            }
            Reject | RejectReplace | RejectCancel | Bust => Tone::Negative,
            DoneForDay | Stopped | Calculated => Tone::Neutral,
        }
    }

    pub const fn group(self) -> ActionGroup {
        match self {
            Acknowledge | PartialFill | FullFill | Reject => ActionGroup::Common,
            Replace | RejectReplace | PendingReplace => ActionGroup::Replace,
            Cancel | RejectCancel | PendingCancel => ActionGroup::Cancel,
            PendingNew | Status | Expire | DoneForDay | Stopped | Suspended | Calculated => {
                ActionGroup::Lifecycle
            }
            Restate | Correct | Bust => ActionGroup::Adjustment,
        }
    }

    /// True for the 10 core lifecycle actions always shown on the primary horizontal toolbar row.
    pub const fn primary(self) -> bool {
        matches!(
            self.group(),
            ActionGroup::Common | ActionGroup::Replace | ActionGroup::Cancel
        )
    }

    /// True when the action usually has complete defaults for 1-click quick send.
    pub const fn quick_sendable(self) -> bool {
        !matches!(
            self,
            PartialFill | RejectReplace | RejectCancel | Restate | Correct | Bust
        )
    }

    pub const fn tooltip(self) -> &'static str {
        match self {
            Acknowledge => "Acknowledge new order (35=8 · 150=0, 39=0)",
            PartialFill => "Send partial fill (35=8 · 150=F/1, 39=1)",
            FullFill => "Send full fill (35=8 · 150=F/2, 39=2)",
            Reject => "Reject order (35=8 · 150=8, 39=8)",
            Replace => "Accept Replace / RPLD (35=8 · 150=5 Replaced)",
            RejectReplace => "Reject Replace request (35=9 · 434=2)",
            PendingReplace => "Pending Replace (35=8 · 150=E, 39=E)",
            Cancel => "Accept Cancel / CXLD (35=8 · 150=4, 39=4)",
            RejectCancel => "Reject Cancel request (35=9 · 434=1)",
            PendingCancel => "Pending Cancel (35=8 · 150=6, 39=6)",
            PendingNew => "Pending New (35=8 · 150=A, 39=A)",
            Status => "Order Status report (35=8 · 150=I, 17=0)",
            Expire => "Expire order (35=8 · 150=C, 39=C)",
            DoneForDay => "Done for Day (35=8 · 150=3, 39=3)",
            Stopped => "Stopped (35=8 · 150=7, 39=7)",
            Suspended => "Suspended (35=8 · 150=9, 39=9)",
            Calculated => "Calculated (35=8 · 150=B, 39=B)",
            Restate => "Unsolicited Restatement (35=8 · 150=D)",
            Correct => "Trade Correction (35=8 · 150=G)",
            Bust => "Trade Bust / Cancel (35=8 · 150=H)",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Acknowledge => "acknowledge",
            PartialFill => "partial_fill",
            FullFill => "full_fill",
            Reject => "reject",
            PendingNew => "pending_new",
            PendingCancel => "pending_cancel",
            Cancel => "cancel",
            PendingReplace => "pending_replace",
            Replace => "replace",
            RejectCancel => "reject_cancel",
            RejectReplace => "reject_replace",
            Status => "status",
            Expire => "expire",
            DoneForDay => "done_for_day",
            Stopped => "stopped",
            Suspended => "suspended",
            Calculated => "calculated",
            Restate => "restate",
            Correct => "correct",
            Bust => "bust",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        ALL.iter().copied().find(|action| action.key() == key)
    }

    pub fn less_common(self) -> bool {
        matches!(
            self,
            Expire | DoneForDay | Stopped | Suspended | Calculated | Restate | Correct | Bust
        )
    }

    pub(crate) fn msg_type(self) -> &'static str {
        if self.cancel_reject().is_some() {
            "9"
        } else {
            "8"
        }
    }

    pub(super) fn cancel_reject(self) -> Option<&'static str> {
        match self {
            RejectCancel => Some("1"),
            RejectReplace => Some("2"),
            _ => None,
        }
    }

    pub(crate) fn status(self, version: Version) -> &'static str {
        match self {
            Acknowledge => "0",
            PartialFill => "1",
            FullFill => "2",
            DoneForDay => "3",
            Cancel => "4",
            Replace if version != Version::Fix44 => "5",
            PendingCancel => "6",
            Stopped => "7",
            Reject => "8",
            Suspended => "9",
            PendingNew => "A",
            Calculated => "B",
            Expire => "C",
            PendingReplace => "E",
            _ => "",
        }
    }

    pub(crate) fn exec_type(self, version: Version, status: &str, fill_type: &str) -> String {
        match self {
            Restate => "D",
            Replace => "5",
            Correct | Bust if version == Version::Fix42 => fill_type,
            Status if version == Version::Fix42 => status,
            PartialFill | FullFill if version != Version::Fix42 => "F",
            Correct => "G",
            Bust => "H",
            Status => "I",
            _ => self.status(version),
        }
        .into()
    }

    pub(crate) fn transaction(self) -> &'static str {
        match self {
            Bust => "1",
            Correct => "2",
            Status => "3",
            _ => "0",
        }
    }

    pub(super) fn references_trade(self) -> bool {
        TRADE.contains(&self)
    }

    pub(crate) fn has_trade_values(self) -> bool {
        matches!(self, PartialFill | FullFill | Correct)
    }
}

/// The complete receiver action catalog as JSON for the web UI (one source of truth).
pub fn catalog_json() -> String {
    let items: Vec<serde_json::Value> = ALL
        .iter()
        .map(|&action| {
            serde_json::json!({
                "key": action.key(),
                "label": action.label(),
                "short_label": action.short_label(),
                "group": action.group().key(),
                "group_label": action.group().label(),
                "tone": action.tone().key(),
                "tooltip": action.tooltip(),
                "primary": action.primary(),
                "quick_sendable": action.quick_sendable(),
                "less_common": action.less_common(),
                "msg_type": action.msg_type(),
            })
        })
        .collect();
    serde_json::Value::Array(items).to_string()
}
