//! One status vocabulary: the label and tone of each session state, side (54), and order
//! status (39). The desktop UI, the TUI, and the web page all read it; the web page gets it
//! from [`vocabulary_json`].

use serde::{Deserialize, Serialize};

use crate::transport::Phase;

/// Meaning of a status color. Each frontend maps a tone to its own colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Accent,
    Positive,
    Negative,
    Warning,
    Info,
}

impl Tone {
    /// Stable key for the web page.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Accent => "accent",
            Self::Positive => "positive",
            Self::Negative => "negative",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

macro_rules! vocabulary {
    (
        $(#[$meta:meta])*
        $name:ident { $($variant:ident = ($key:literal, $label:literal, $tone:ident)),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant,)+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)+];

            /// The FIX value, or the stable key of a state with no FIX value.
            pub const fn key(self) -> &'static str {
                match self { $(Self::$variant => $key,)+ }
            }

            pub fn from_key(key: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|item| item.key() == key)
            }

            /// The label and the tone.
            pub const fn status(self) -> (&'static str, Tone) {
                match self { $(Self::$variant => ($label, Tone::$tone),)+ }
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.key())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let key = String::deserialize(deserializer)?;
                Self::from_key(&key).ok_or_else(|| serde::de::Error::custom("unknown status key"))
            }
        }
    };
}

vocabulary! {
    /// A session state that the engine reports.
    SessionState {
        Starting = ("starting", "Starting", Warning),
        Listening = ("listening", "Listening", Info),
        LoggingOn = ("logging_on", "Logging on", Warning),
        Active = ("active", "Active", Positive),
        LoggingOut = ("logging_out", "Logging out", Warning),
        Stopping = ("stopping", "Stopping", Warning),
        Stopped = ("stopped", "Stopped", Neutral),
    }
}

vocabulary! {
    /// Side (54): every value of the FIX 4.2, 4.3, and 4.4 dictionaries.
    Side {
        Buy = ("1", "Buy", Positive),
        Sell = ("2", "Sell", Negative),
        BuyMinus = ("3", "Buy minus", Positive),
        SellPlus = ("4", "Sell plus", Negative),
        SellShort = ("5", "Sell short", Negative),
        SellShortExempt = ("6", "Sell short exempt", Negative),
        Undisclosed = ("7", "Undisclosed", Neutral),
        Cross = ("8", "Cross", Info),
        CrossShort = ("9", "Cross short", Info),
        CrossShortExempt = ("A", "Cross short exempt", Info),
        AsDefined = ("B", "As defined", Info),
        Opposite = ("C", "Opposite", Info),
        Subscribe = ("D", "Subscribe", Neutral),
        Redeem = ("E", "Redeem", Neutral),
        Lend = ("F", "Lend", Neutral),
        Borrow = ("G", "Borrow", Neutral),
    }
}

vocabulary! {
    /// OrdStatus (39): every value of the FIX 4.2, 4.3, and 4.4 dictionaries.
    OrdStatus {
        New = ("0", "New", Info),
        PartiallyFilled = ("1", "Partially filled", Accent),
        Filled = ("2", "Filled", Positive),
        DoneForDay = ("3", "Done for day", Neutral),
        Canceled = ("4", "Canceled", Neutral),
        Replaced = ("5", "Replaced", Info),
        PendingCancel = ("6", "Pending cancel", Warning),
        Stopped = ("7", "Stopped", Info),
        Rejected = ("8", "Rejected", Negative),
        Suspended = ("9", "Suspended", Warning),
        PendingNew = ("A", "Pending new", Warning),
        Calculated = ("B", "Calculated", Neutral),
        Expired = ("C", "Expired", Neutral),
        AcceptedForBidding = ("D", "Accepted for bidding", Info),
        PendingReplace = ("E", "Pending replace", Warning),
    }
}

vocabulary! {
    /// An order with no execution report yet, so with no OrdStatus.
    Unreported {
        Sent = ("sent", "Sent", Neutral),
        Incoming = ("incoming", "Incoming", Info),
        AutomationSkipped = ("automation_skipped", "Automation skipped", Warning),
    }
}

impl SessionState {
    /// The state of a session in `phase`; `stopping` when a stop is still in progress.
    pub const fn of(phase: Phase, stopping: bool) -> Self {
        use fix_session::State;
        if stopping {
            return Self::Stopping;
        }
        match phase {
            Phase::Starting => Self::Starting,
            Phase::Listening => Self::Listening,
            Phase::Link(State::AwaitingLogon | State::LogonSent) => Self::LoggingOn,
            Phase::Link(State::Active) => Self::Active,
            Phase::Link(State::LogoutSent | State::Disconnecting) => Self::LoggingOut,
            Phase::Link(State::Disconnected) | Phase::Stopped => Self::Stopped,
        }
    }

    /// The label alone.
    pub const fn label(self) -> &'static str {
        self.status().0
    }
}

/// Label and tone of a Side (54) value. A value that no dictionary defines shows as itself.
pub fn side(value: &str) -> (&str, Tone) {
    match Side::from_key(value) {
        Some(known) => known.status(),
        None => (value, Tone::Neutral),
    }
}

/// True for the sides that sell: the ones with the Negative tone.
pub fn is_sell_side(value: &str) -> bool {
    side(value).1 == Tone::Negative
}

/// Label and tone of an OrdStatus (39) value. A value that no dictionary defines shows as
/// itself.
pub fn ord_status(value: &str) -> (&str, Tone) {
    match OrdStatus::from_key(value) {
        Some(known) => known.status(),
        None => (value, Tone::Neutral),
    }
}

/// Label and tone of an order: its OrdStatus (39), or `unreported` before the first report.
pub fn order_status(ord_status: &str, unreported: Unreported) -> (&str, Tone) {
    if ord_status.is_empty() {
        unreported.status()
    } else {
        self::ord_status(ord_status)
    }
}

/// The whole vocabulary as JSON for the web page: kind -> key -> [label, tone].
pub fn vocabulary_json() -> String {
    fn kind(
        items: impl Iterator<Item = (&'static str, (&'static str, Tone))>,
    ) -> serde_json::Value {
        items
            .map(|(key, (label, tone))| (key.to_owned(), serde_json::json!([label, tone.key()])))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
    serde_json::json!({
        "session": kind(SessionState::ALL.iter().map(|s| (s.key(), s.status()))),
        "side": kind(Side::ALL.iter().map(|s| (s.key(), s.status()))),
        "ord_status": kind(OrdStatus::ALL.iter().map(|s| (s.key(), s.status()))),
        "unreported": kind(Unreported::ALL.iter().map(|s| (s.key(), s.status()))),
    })
    .to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use fix_dict::Version;

    use super::*;

    const VERSIONS: [Version; 3] = [Version::Fix42, Version::Fix43, Version::Fix44];

    fn dictionary_values(tag: u32) -> Vec<&'static str> {
        let mut values: Vec<&str> = VERSIONS
            .iter()
            .flat_map(|version| version.dictionary().field(tag).unwrap().values)
            .map(|value| value.value)
            .collect();
        values.sort_unstable();
        values.dedup();
        values
    }

    /// Every dictionary value has its own label, never the generic fallback.
    #[test]
    fn every_side_and_ord_status_value_of_the_dictionaries_has_a_label_and_tone() {
        for value in dictionary_values(54) {
            let (label, _) = side(value);
            assert!(Side::from_key(value).is_some(), "Side {value} has no state");
            assert_ne!(label, value, "Side {value} falls through");
        }
        for value in dictionary_values(39) {
            let (label, _) = ord_status(value);
            assert!(
                OrdStatus::from_key(value).is_some(),
                "OrdStatus {value} has no state"
            );
            assert_ne!(label, value, "OrdStatus {value} falls through");
        }
        assert_eq!(dictionary_values(54).len(), Side::ALL.len());
        assert_eq!(dictionary_values(39).len(), OrdStatus::ALL.len());
    }

    #[test]
    fn the_spec_tones_hold() {
        use Tone::{Accent, Info, Negative, Neutral, Positive, Warning};
        let sides = [
            ("1", Positive),
            ("2", Negative),
            ("5", Negative),
            ("6", Negative),
        ];
        for (value, tone) in sides {
            assert_eq!(side(value).1, tone, "Side {value}");
        }
        let statuses = [
            ("0", "New", Info),
            ("1", "Partially filled", Accent),
            ("2", "Filled", Positive),
            ("4", "Canceled", Neutral),
            ("8", "Rejected", Negative),
            ("6", "Pending cancel", Warning),
            ("A", "Pending new", Warning),
            ("E", "Pending replace", Warning),
            ("C", "Expired", Neutral),
        ];
        for (value, label, tone) in statuses {
            assert_eq!(ord_status(value), (label, tone), "OrdStatus {value}");
        }
        assert_eq!(side("Z"), ("Z", Neutral));
        assert_eq!(ord_status(""), ("", Neutral));
        assert!(is_sell_side("5") && !is_sell_side("1") && !is_sell_side("B"));
    }

    /// Every phase the transport reports and a stop in progress map to one state.
    #[test]
    fn every_session_phase_maps_to_one_state() {
        use fix_session::State;
        let phases = [
            (Phase::Starting, SessionState::Starting),
            (Phase::Listening, SessionState::Listening),
            (Phase::Link(State::Disconnected), SessionState::Stopped),
            (Phase::Link(State::LogonSent), SessionState::LoggingOn),
            (Phase::Link(State::AwaitingLogon), SessionState::LoggingOn),
            (Phase::Link(State::Active), SessionState::Active),
            (Phase::Link(State::LogoutSent), SessionState::LoggingOut),
            (Phase::Link(State::Disconnecting), SessionState::LoggingOut),
            (Phase::Stopped, SessionState::Stopped),
        ];
        for (phase, state) in phases {
            assert_eq!(SessionState::of(phase, false), state, "{phase:?}");
            assert_eq!(SessionState::of(phase, true), SessionState::Stopping);
        }
        let labels: std::collections::BTreeSet<_> =
            SessionState::ALL.iter().map(|s| s.label()).collect();
        assert_eq!(labels.len(), SessionState::ALL.len());
        assert_eq!(SessionState::Active.status(), ("Active", Tone::Positive));
    }

    #[test]
    fn vocabulary_json_has_every_state_of_each_kind() {
        let json: serde_json::Value = serde_json::from_str(&vocabulary_json()).unwrap();
        assert_eq!(json["side"]["1"], serde_json::json!(["Buy", "positive"]));
        assert_eq!(
            json["ord_status"]["1"],
            serde_json::json!(["Partially filled", "accent"])
        );
        assert_eq!(
            json["session"]["logging_on"],
            serde_json::json!(["Logging on", "warning"])
        );
        assert_eq!(json["side"].as_object().unwrap().len(), Side::ALL.len());
        assert_eq!(
            json["ord_status"].as_object().unwrap().len(),
            OrdStatus::ALL.len()
        );
        assert_eq!(
            json["session"].as_object().unwrap().len(),
            SessionState::ALL.len()
        );
        assert_eq!(
            json["unreported"].as_object().unwrap().len(),
            Unreported::ALL.len()
        );
    }
}
