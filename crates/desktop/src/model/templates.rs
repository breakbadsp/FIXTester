use std::collections::BTreeMap;

use fix_dict::Version;
use serde::{Deserialize, Serialize};

use super::OrderValues;
use super::blotter::{ColumnLayout, TimelineLayout};
use super::dock::{DockLayout, Splits};
use super::execution::automation::{Response, Rule, Settings};
use crate::status::Side;
use crate::store::Categories;
use crate::{Result, invalid};

/// The Side (54) choices of the New Order and Replace tickets. Labels come from
/// [`crate::status::Side`].
pub const TICKET_SIDES: &[Side] = &[
    Side::Buy,
    Side::Sell,
    Side::SellShort,
    Side::SellShortExempt,
];

/// Standard FIX tag 40 (OrdType) choices supported by New Order and Replace dialogs.
pub const ORDER_TYPE_OPTIONS: &[(&str, &str, &str)] = &[
    ("2", "Limit", "40=2 · Limit order (requires Price 44)"),
    ("1", "Market", "40=1 · Market order"),
    ("3", "Stop", "40=3 · Stop order (requires StopPx 99)"),
    (
        "4",
        "Stop-Lim",
        "40=4 · Stop-Limit order (requires Price 44 and StopPx 99)",
    ),
    (
        "P",
        "Pegged",
        "40=P · Pegged order (optional cap Price 44 and PegOffset 211)",
    ),
];

/// Standard FIX tag 59 (TimeInForce) choices.
pub const TIF_OPTIONS: &[(&str, &str, &str)] = &[
    ("", "Auto", "Omit TimeInForce (broker default Day)"),
    ("0", "DAY", "59=0 · Day order"),
    ("3", "IOC", "59=3 · Immediate or Cancel"),
    ("1", "GTC", "59=1 · Good Till Cancel"),
    ("4", "FOK", "59=4 · Fill or Kill"),
    ("2", "OPG", "59=2 · At the Opening (OPG)"),
    ("7", "CLS", "59=7 · At the Close (FIX 4.3/4.4)"),
    (
        "6",
        "GTD",
        "59=6 · Good Till Date (432 ExpireDate or 126 ExpireTime)",
    ),
];

/// Standard FIX tag 21 (HandlInst) choices shown in New Order and Replace dialogs.
pub const HANDL_INST_OPTIONS: &[(&str, &str, &str)] = &[
    (
        "",
        "Auto",
        "Default: sends 21=1 on FIX 4.2/4.3, omitted on FIX 4.4",
    ),
    (
        "1",
        "DMA",
        "21=1 · Automated execution, private, no broker intervention (DMA)",
    ),
    (
        "2",
        "Algo",
        "21=2 · Automated execution, public, broker intervention OK (Algo / Broker)",
    ),
    ("3", "CARE", "21=3 · Manual order, best execution (CARE)"),
];

/// Standard FIX tag 22 (SecurityIDSource / IDSource) choices.
pub const SECURITY_ID_SOURCE_OPTIONS: &[(&str, &str, &str)] = &[
    ("", "None", "Omit tag 22"),
    ("4", "ISIN (4)", "22=4 · ISIN Number (e.g. US0378331005)"),
    (
        "5",
        "RIC (5)",
        "22=5 · Reuters Instrument Code (e.g. AAPL.OQ)",
    ),
    ("2", "SEDOL (2)", "22=2 · SEDOL (e.g. 2046251)"),
    ("1", "CUSIP (1)", "22=1 · CUSIP (e.g. 037833100)"),
    ("8", "ExchSym (8)", "22=8 · Exchange Symbol"),
    ("A", "BBG (A)", "22=A · Bloomberg Symbol (FIX 4.3/4.4)"),
];

/// Metadata for common optional FIX order tags supported in 35=D and 35=G.
#[derive(Debug, Clone, Copy)]
pub struct OrderTagSpec {
    pub tag: u32,
    pub label: &'static str,
    pub hint: &'static str,
    pub default_value: &'static str,
    pub presets: &'static [(&'static str, &'static str)],
    pub fix42: bool,
    pub fix43: bool,
    pub fix44: bool,
}

impl OrderTagSpec {
    pub const fn supported_in(self, version: Version) -> bool {
        match version {
            Version::Fix42 => self.fix42,
            Version::Fix43 => self.fix43,
            Version::Fix44 => self.fix44,
        }
    }
}

/// Complete catalog of common optional FIX tags on NewOrderSingle (35=D) and
/// OrderCancelReplaceRequest (35=G), along with standard preset values and defaults.
pub const COMMON_ORDER_TAG_SPECS: &[OrderTagSpec] = &[
    OrderTagSpec {
        tag: 1,
        label: "Account",
        hint: "Account ID (e.g. ACCT1)",
        default_value: "ACCT1",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 15,
        label: "Currency",
        hint: "ISO currency (USD, EUR, GBP)",
        default_value: "USD",
        presets: &[
            ("USD", "USD"),
            ("EUR", "EUR"),
            ("GBP", "GBP"),
            ("JPY", "JPY"),
            ("HKD", "HKD"),
            ("CHF", "CHF"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 100,
        label: "ExDestination",
        hint: "Execution venue MIC (e.g. XNAS)",
        default_value: "XNAS",
        presets: &[
            ("XNAS", "XNAS (Nasdaq)"),
            ("XNYS", "XNYS (NYSE)"),
            ("BATS", "BATS (Cboe BZX)"),
            ("IEXG", "IEXG (IEX)"),
            ("XLON", "XLON (LSE)"),
            ("ARCX", "ARCX (NYSE Arca)"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 18,
        label: "ExecInst",
        hint: "1=NotHeld, 6=PostOnly, G=AON, M=MidPeg",
        default_value: "1",
        presets: &[
            ("1", "1 · Not Held"),
            ("2", "2 · Work"),
            ("5", "5 · Held"),
            ("6", "6 · Post-Only (DoNotInit)"),
            ("G", "G · All or None (AON)"),
            ("M", "M · Mid-Price Peg"),
            ("P", "P · Market Peg"),
            ("R", "R · Primary Peg"),
            ("W", "W · Peg to VWAP"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 110,
        label: "MinQty",
        hint: "Minimum fill qty",
        default_value: "10",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 111,
        label: "MaxFloor",
        hint: "Iceberg / display qty",
        default_value: "100",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 167,
        label: "SecurityType",
        hint: "CS, FUT, OPT, ETF, CORP, FOR",
        default_value: "CS",
        presets: &[
            ("CS", "CS · Common Stock"),
            ("FUT", "FUT · Future"),
            ("OPT", "OPT · Option"),
            ("CORP", "CORP · Corporate Bond"),
            ("FOR", "FOR · FX"),
            ("MLEG", "MLEG · Multileg"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 207,
        label: "SecurityExchange",
        hint: "Primary listing MIC (e.g. XNAS)",
        default_value: "XNAS",
        presets: &[
            ("XNAS", "XNAS (Nasdaq)"),
            ("XNYS", "XNYS (NYSE)"),
            ("XLON", "XLON (LSE)"),
            ("XTKS", "XTKS (Tokyo)"),
            ("XHKG", "XHKG (Hong Kong)"),
            ("XCME", "XCME (CME)"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 200,
        label: "Maturity",
        hint: "YYYYMM (for FUT/OPT)",
        default_value: "",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 528,
        label: "OrderCapacity",
        hint: "A=Agency, P=Principal, R=Riskless",
        default_value: "A",
        presets: &[
            ("A", "A · Agency"),
            ("P", "P · Principal"),
            ("R", "R · Riskless Principal"),
            ("G", "G · Proprietary"),
            ("I", "I · Individual"),
            ("W", "W · Agent for Other Member"),
        ],
        fix42: false,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 47,
        label: "Rule80A",
        hint: "A=Agency, I=Individual, J=PropAlgo (4.2)",
        default_value: "A",
        presets: &[
            ("A", "A · Agency Single"),
            ("I", "I · Individual"),
            ("C", "C · Proprietary Non-Algo"),
            ("J", "J · Proprietary Algo"),
            ("K", "K · Agency Algo"),
        ],
        fix42: true,
        fix43: true,
        fix44: false,
    },
    OrderTagSpec {
        tag: 77,
        label: "PositionEffect",
        hint: "O=Open, C=Close, R=Rolled, F=FIFO",
        default_value: "O",
        presets: &[
            ("O", "O · Open"),
            ("C", "C · Close"),
            ("R", "R · Rolled"),
            ("F", "F · FIFO"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 63,
        label: "SettlType",
        hint: "0=Regular, 1=Cash, 2=T+1, 3=T+2",
        default_value: "0",
        presets: &[
            ("0", "0 · Regular"),
            ("1", "1 · Cash (T+0)"),
            ("2", "2 · Next Day (T+1)"),
            ("3", "3 · T+2"),
            ("4", "4 · T+3"),
        ],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 114,
        label: "LocateReqd",
        hint: "N=No (located), Y=Yes (short locate)",
        default_value: "N",
        presets: &[("N", "N · No (Located)"), ("Y", "Y · Yes (Locate Reqd)")],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 211,
        label: "PegOffset",
        hint: "Signed price offset (e.g. 0.01, -0.02)",
        default_value: "0.01",
        presets: &[("0", "0 · At Peg"), ("0.01", "+0.01"), ("-0.01", "-0.01")],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 847,
        label: "TargetStrategy",
        hint: "1=VWAP, 2=Participate, 3=MinImpact (4.4)",
        default_value: "1",
        presets: &[
            ("1", "1 · VWAP"),
            ("2", "2 · Participate (POV)"),
            ("3", "3 · Minimize Impact (IS)"),
        ],
        fix42: false,
        fix43: false,
        fix44: true,
    },
    OrderTagSpec {
        tag: 126,
        label: "ExpireTime",
        hint: "YYYYMMDD-HH:MM:SS (UTC)",
        default_value: "",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
    OrderTagSpec {
        tag: 58,
        label: "Text",
        hint: "Free-text order note",
        default_value: "",
        presets: &[],
        fix42: true,
        fix43: true,
        fix44: true,
    },
];

/// Frequent optional FIX tags that the user can toggle on or off in the Order dialog.
pub const OPTIONAL_ORDER_FIELDS: &[(u32, &str, &str)] = &[
    (1, "Account", "Account ID"),
    (15, "Currency", "USD, EUR, GBP"),
    (100, "ExDestination", "Venue MIC / code"),
    (18, "ExecInst", "1=NotHeld, 6=PostOnly, G=AON"),
    (110, "MinQty", "Minimum fill qty"),
    (111, "MaxFloor", "Iceberg display qty"),
    (167, "SecurityType", "CS, FUT, OPT"),
    (207, "SecurityExchange", "Listing MIC (XNAS)"),
    (200, "Maturity", "YYYYMM"),
    (528, "OrderCapacity", "A=Agency, P=Principal (4.3/4.4)"),
    (47, "Rule80A", "A=Agency, I=Indiv (4.2/4.3)"),
    (77, "PositionEffect", "O=Open, C=Close"),
    (63, "SettlType", "0=Regular, 2=T+1, 3=T+2"),
    (114, "LocateReqd", "N=No, Y=Yes"),
    (211, "PegOffset", "Peg price offset"),
    (847, "TargetStrategy", "1=VWAP, 2=POV, 3=IS (4.4)"),
    (126, "ExpireTime", "YYYYMMDD-HH:MM:SS"),
    (58, "Text", "Order note"),
];

pub fn order_tag_spec(tag: u32) -> Option<&'static OrderTagSpec> {
    COMMON_ORDER_TAG_SPECS.iter().find(|spec| spec.tag == tag)
}

/// Returns `true` if `tag` is edited directly in the New Order / Replace dialog
/// via `OrderValues.optional` (and therefore extracted from `Order::carried` on Replace).
pub fn is_editable_order_tag(tag: u32) -> bool {
    matches!(tag, 21 | 22 | 48) || COMMON_ORDER_TAG_SPECS.iter().any(|spec| spec.tag == tag)
}

/// Populates standard institutional QA defaults for blank common fields on an order
/// without overwriting values the user has already entered.
pub fn apply_common_order_defaults(version: Version, values: &mut OrderValues) {
    if values.symbol.trim().is_empty() {
        values.symbol = "AAPL".into();
    }
    if values.quantity.trim().is_empty() {
        values.quantity = "100".into();
    }
    if matches!(values.order_type.as_str(), "" | "2" | "4") && values.price.trim().is_empty() {
        values.price = "190.50".into();
    }
    if values.time_in_force.is_empty() {
        values.time_in_force = "0".into();
    }
    let set_if_empty = |map: &mut BTreeMap<u32, String>, tag: u32, val: &str| {
        if map.get(&tag).is_none_or(|cur| cur.trim().is_empty()) {
            map.insert(tag, val.to_owned());
        }
    };
    set_if_empty(&mut values.optional, 21, "1");
    set_if_empty(&mut values.optional, 22, "8");
    let sym = values.symbol.trim().to_owned();
    set_if_empty(&mut values.optional, 48, &sym);
    set_if_empty(&mut values.optional, 1, "ACCT1");
    set_if_empty(&mut values.optional, 15, "USD");
    set_if_empty(&mut values.optional, 100, "XNAS");
    set_if_empty(&mut values.optional, 167, "CS");
    set_if_empty(&mut values.optional, 207, "XNAS");
    set_if_empty(&mut values.optional, 63, "0");
    if version == Version::Fix42 {
        set_if_empty(&mut values.optional, 47, "A");
    } else {
        set_if_empty(&mut values.optional, 528, "A");
    }
    if matches!(values.side.as_str(), "5" | "6") {
        set_if_empty(&mut values.optional, 114, "N");
    }
}

pub fn default_visible_optional_tags() -> Vec<u32> {
    vec![1, 15, 100, 18]
}

fn default_side() -> String {
    "1".into()
}

fn default_order_type() -> String {
    "2".into()
}

/// Persisted last-entered state of the New Order dialog for a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastOrderDraft {
    #[serde(default)]
    pub symbol: String,
    #[serde(default = "default_side")]
    pub side: String,
    #[serde(default = "default_order_type")]
    pub order_type: String,
    #[serde(default)]
    pub quantity: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub stop_price: String,
    #[serde(default)]
    pub time_in_force: String,
    #[serde(default)]
    pub expire_date: String,
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub optional: BTreeMap<u32, String>,
    #[serde(default)]
    pub additional: String,
    #[serde(default)]
    pub template_name: String,
    #[serde(default)]
    pub keep_open: bool,
}

impl Default for LastOrderDraft {
    fn default() -> Self {
        Self::from_values(OrderValues::default(), String::new(), String::new(), false)
    }
}

impl LastOrderDraft {
    pub fn from_values(
        values: OrderValues,
        additional: String,
        template_name: String,
        keep_open: bool,
    ) -> Self {
        let optional = values
            .optional
            .into_iter()
            .filter_map(|(tag, val)| {
                let trimmed = val.trim();
                (!trimmed.is_empty()).then(|| (tag, trimmed.to_owned()))
            })
            .collect();
        Self {
            symbol: values.symbol,
            side: if values.side.is_empty() {
                "1".into()
            } else {
                values.side
            },
            order_type: if values.order_type.is_empty() {
                "2".into()
            } else {
                values.order_type
            },
            quantity: values.quantity,
            price: values.price,
            stop_price: values.stop_price,
            time_in_force: values.time_in_force,
            expire_date: values.expire_date,
            customer: values.customer,
            optional,
            additional,
            template_name,
            keep_open,
        }
    }

    pub fn into_values(self) -> OrderValues {
        OrderValues {
            symbol: self.symbol,
            side: if self.side.is_empty() {
                "1".into()
            } else {
                self.side
            },
            order_type: if self.order_type.is_empty() {
                "2".into()
            } else {
                self.order_type
            },
            quantity: self.quantity,
            price: self.price,
            stop_price: self.stop_price,
            time_in_force: self.time_in_force,
            expire_date: self.expire_date,
            customer: self.customer,
            optional: self.optional,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderTemplate {
    pub id: Option<i64>,
    pub name: String,
    pub values: OrderValues,
    pub additional: String,
}

impl OrderTemplate {
    pub fn validate(&self) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err(invalid("Enter a template name (1 to 64 characters)."));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationPreset {
    pub id: Option<i64>,
    pub name: String,
    pub settings: Settings,
}

pub fn builtin_automation_presets() -> Vec<AutomationPreset> {
    vec![
        AutomationPreset {
            id: None,
            name: "Happy Path (Ack all)".into(),
            settings: Settings {
                enabled: true,
                rules: [
                    rule(Response::Acknowledge, "", "", ""),
                    rule(Response::Acknowledge, "", "", ""),
                    rule(Response::Acknowledge, "", "", ""),
                ],
            },
        },
        AutomationPreset {
            id: None,
            name: "Instant Full Fill".into(),
            settings: Settings {
                enabled: true,
                rules: [
                    rule(Response::FullFill, "", "", ""),
                    rule(Response::FullFill, "", "", ""),
                    rule(Response::Acknowledge, "", "", ""),
                ],
            },
        },
        AutomationPreset {
            id: None,
            name: "Partial 10 + Ack Cancel".into(),
            settings: Settings {
                enabled: true,
                rules: [
                    rule(Response::PartialFill, "10", "", ""),
                    rule(Response::Acknowledge, "", "", ""),
                    rule(Response::Acknowledge, "", "", ""),
                ],
            },
        },
        AutomationPreset {
            id: None,
            name: "Reject All".into(),
            settings: Settings {
                enabled: true,
                rules: [
                    rule(Response::Reject, "", "", "Rejected by QA preset"),
                    rule(Response::Reject, "", "", "Replace rejected by QA preset"),
                    rule(Response::Reject, "", "", "Cancel rejected by QA preset"),
                ],
            },
        },
        AutomationPreset {
            id: None,
            name: "All Manual".into(),
            settings: Settings::default(),
        },
    ]
}

fn rule(response: Response, quantity: &str, price: &str, text: &str) -> Rule {
    Rule {
        response,
        quantity: quantity.into(),
        price: price.into(),
        text: text.into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeftTab {
    #[default]
    Sessions,
    Templates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeId {
    #[default]
    Dark,
    Light,
    MeadowJade,
}

impl ThemeId {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::MeadowJade];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::MeadowJade => "meadow_jade",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::MeadowJade => "Meadow Jade",
        }
    }

    /// Removed theme keys from older layouts open in Dark.
    pub fn from_key(key: &str) -> Self {
        match key.trim() {
            "light" => Self::Light,
            "meadow_jade" => Self::MeadowJade,
            _ => Self::Dark,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceLayout {
    pub id: Option<i64>,
    pub name: String,
    pub theme: ThemeId,
    pub dock: DockLayout,
    pub splits: Splits,
    pub show_blotter: bool,
    pub left_tab: LeftTab,
    /// Message categories that the timeline shows.
    pub categories: Categories,
    pub visible_optional_tags: Vec<u32>,
    pub blotter_columns: ColumnLayout,
    pub timeline_columns: TimelineLayout,
    pub show_all_receiver_actions: bool,
}

impl Default for WorkspaceLayout {
    fn default() -> Self {
        Self {
            id: None,
            name: "3-Col QA Default".into(),
            theme: ThemeId::default(),
            dock: DockLayout::default(),
            splits: Splits::default(),
            show_blotter: true,
            left_tab: LeftTab::Sessions,
            categories: Categories::VIEW,
            visible_optional_tags: default_visible_optional_tags(),
            blotter_columns: ColumnLayout::default(),
            timeline_columns: TimelineLayout::default(),
            show_all_receiver_actions: false,
        }
    }
}

impl WorkspaceLayout {
    /// Puts the panels of every view back to their first place and size. Other choices, such as
    /// the theme, the columns, and hidden orders, stay.
    pub fn reset_panels(&mut self) {
        self.dock = DockLayout::default();
        self.splits = Splits::default();
    }
}

pub fn builtin_layouts() -> Vec<WorkspaceLayout> {
    vec![
        WorkspaceLayout::default(),
        WorkspaceLayout {
            name: "2-Col + Bottom Inspector".into(),
            dock: DockLayout::with_bottom_inspector(),
            show_blotter: true,
            ..WorkspaceLayout::default()
        },
        WorkspaceLayout {
            name: "Compact Timeline Focus".into(),
            dock: DockLayout::with_widths(200.0, 320.0),
            show_blotter: false,
            ..WorkspaceLayout::default()
        },
    ]
}

pub fn encode_optional_tags(tags: &BTreeMap<u32, String>) -> String {
    tags.iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(tag, value)| format!("{tag}={}", escape_field(value.trim())))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn decode_optional_tags(raw: &str) -> BTreeMap<u32, String> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        if let Some((tag, value)) = line.split_once('=')
            && let Ok(number) = tag.trim().parse::<u32>()
        {
            let value = unescape_field(value);
            if !value.is_empty() {
                map.insert(number, value);
            }
        }
    }
    map
}

pub fn encode_automation_rules(rules: &[Rule; 3]) -> String {
    rules
        .iter()
        .map(|item| {
            format!(
                "{}|{}|{}|{}",
                response_code(item.response),
                escape_field(&item.quantity),
                escape_field(&item.price),
                escape_field(&item.text)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn decode_automation_rules(raw: &str) -> [Rule; 3] {
    let mut out = [Rule::default(), Rule::default(), Rule::default()];
    for (slot, line) in out.iter_mut().zip(raw.lines()) {
        let mut parts = line.splitn(4, '|');
        let code = parts.next().unwrap_or_default();
        slot.response = parse_response_code(code);
        slot.quantity = unescape_field(parts.next().unwrap_or_default());
        slot.price = unescape_field(parts.next().unwrap_or_default());
        slot.text = unescape_field(parts.next().unwrap_or_default());
    }
    out
}

pub fn encode_layout(layout: &WorkspaceLayout) -> String {
    let tab = match layout.left_tab {
        LeftTab::Sessions => "sessions",
        LeftTab::Templates => "templates",
    };
    let tags = layout
        .visible_optional_tags
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "panels={}\nsplits={}\nblotter={}\ntab={tab}\ncategories={}\ntags={tags}\ntheme={}\nblotter_cols={}\ntimeline_cols={}\nreceiver_all={}",
        layout.dock.encode(),
        layout.splits.encode(),
        u8::from(layout.show_blotter),
        layout.categories.encode(),
        layout.theme.key(),
        layout.blotter_columns.encode(),
        layout.timeline_columns.encode(),
        u8::from(layout.show_all_receiver_actions),
    )
}

pub fn decode_layout(id: Option<i64>, name: String, raw: &str) -> WorkspaceLayout {
    let mut layout = WorkspaceLayout {
        id,
        name,
        ..WorkspaceLayout::default()
    };
    // Layouts saved before the category set have `hide_hb`; it maps to the Heartbeat category.
    let mut categories = None;
    let mut hide_heartbeats = None;
    // Layouts saved before panels could move have `dock`, `left`, `right`, and `bottom`.
    let mut dock = None;
    let mut old_bottom = false;
    let mut old_sizes = [None; 3];
    for line in raw.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "panels" => dock = Some(DockLayout::decode(value)),
            "splits" => layout.splits = Splits::decode(value),
            "dock" => old_bottom = value == "bottom",
            "left" => old_sizes[0] = value.parse().ok(),
            "right" => old_sizes[1] = value.parse().ok(),
            "bottom" => old_sizes[2] = value.parse().ok(),
            "blotter" => layout.show_blotter = value != "0",
            "tab" => {
                layout.left_tab = if value == "templates" {
                    LeftTab::Templates
                } else {
                    LeftTab::Sessions
                };
            }
            "tags" => {
                layout.visible_optional_tags = value
                    .split(',')
                    .filter_map(|item| item.trim().parse::<u32>().ok())
                    .collect();
            }
            "theme" => layout.theme = ThemeId::from_key(value),
            "receiver_all" => layout.show_all_receiver_actions = value == "1",
            "timeline_cols" => layout.timeline_columns = TimelineLayout::parse(value),
            "blotter_cols" => layout.blotter_columns = ColumnLayout::parse(value),
            "categories" => categories = Some(Categories::parse(value)),
            "hide_hb" => hide_heartbeats = Some(value == "1"),
            _ => {}
        }
    }
    layout.dock = dock.unwrap_or_else(|| DockLayout::decode_old(old_bottom, old_sizes));
    layout.categories = categories.unwrap_or_else(|| {
        hide_heartbeats.map_or(Categories::VIEW, |hide| {
            Categories::VIEW.with(crate::store::Category::Heartbeat, !hide)
        })
    });
    layout
}

/// Export order templates as a portable JSON document (no external serde dependency).
pub fn export_templates_json(templates: &[OrderTemplate]) -> String {
    let mut out = String::from("[\n");
    for (index, tpl) in templates.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        let v = &tpl.values;
        out.push_str("  {\n");
        push_json_field(&mut out, "name", &tpl.name, true);
        push_json_field(&mut out, "symbol", &v.symbol, true);
        push_json_field(&mut out, "side", &v.side, true);
        push_json_field(&mut out, "order_type", &v.order_type, true);
        push_json_field(&mut out, "quantity", &v.quantity, true);
        push_json_field(&mut out, "price", &v.price, true);
        push_json_field(&mut out, "stop_price", &v.stop_price, true);
        push_json_field(&mut out, "time_in_force", &v.time_in_force, true);
        push_json_field(&mut out, "expire_date", &v.expire_date, true);
        push_json_field(&mut out, "customer", &v.customer, true);
        push_json_field(
            &mut out,
            "optional_tags",
            &encode_optional_tags(&v.optional),
            true,
        );
        push_json_field(&mut out, "additional", &tpl.additional, false);
        out.push_str("  }");
    }
    out.push_str("\n]\n");
    out
}

/// Import order templates exported by [`export_templates_json`].
pub fn import_templates_json(input: &str) -> Result<Vec<OrderTemplate>> {
    let mut cursor = JsonCursor::new(input);
    cursor.skip_ws();
    cursor.expect_byte(b'[')?;
    let mut templates = Vec::new();
    cursor.skip_ws();
    if cursor.peek() == Some(b']') {
        return Ok(templates);
    }
    loop {
        cursor.skip_ws();
        templates.push(parse_template_object(&mut cursor)?);
        cursor.skip_ws();
        match cursor.next_byte() {
            Some(b',') => {}
            Some(b']') => break,
            _ => return Err(invalid("Invalid templates JSON: expected ',' or ']'.")),
        }
    }
    Ok(templates)
}

fn parse_template_object(cursor: &mut JsonCursor<'_>) -> Result<OrderTemplate> {
    cursor.expect_byte(b'{')?;
    let mut tpl = OrderTemplate {
        id: None,
        name: String::new(),
        values: OrderValues::default(),
        additional: String::new(),
    };
    cursor.skip_ws();
    if cursor.peek() == Some(b'}') {
        cursor.next_byte();
        tpl.validate()?;
        return Ok(tpl);
    }
    loop {
        cursor.skip_ws();
        let key = cursor.read_string()?;
        cursor.skip_ws();
        cursor.expect_byte(b':')?;
        cursor.skip_ws();
        let value = cursor.read_string()?;
        apply_template_field(&mut tpl, &key, value);
        cursor.skip_ws();
        match cursor.next_byte() {
            Some(b',') => {}
            Some(b'}') => break,
            _ => return Err(invalid("Invalid templates JSON: expected ',' or '}'.")),
        }
    }
    tpl.validate()?;
    Ok(tpl)
}

fn apply_template_field(tpl: &mut OrderTemplate, key: &str, value: String) {
    match key {
        "name" => tpl.name = value,
        "symbol" => tpl.values.symbol = value,
        "side" => tpl.values.side = value,
        "order_type" => tpl.values.order_type = if value.is_empty() { "2".into() } else { value },
        "quantity" => tpl.values.quantity = value,
        "price" => tpl.values.price = value,
        "stop_price" => tpl.values.stop_price = value,
        "time_in_force" => tpl.values.time_in_force = value,
        "expire_date" => tpl.values.expire_date = value,
        "customer" => tpl.values.customer = value,
        "optional_tags" => tpl.values.optional = decode_optional_tags(&value),
        "additional" => tpl.additional = value,
        _ => {}
    }
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        if self.next_byte() == Some(expected) {
            Ok(())
        } else {
            Err(invalid(format!(
                "Invalid templates JSON: expected '{}'.",
                char::from(expected)
            )))
        }
    }

    fn read_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(byte) = self.next_byte() {
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self
                        .next_byte()
                        .ok_or_else(|| invalid("Unterminated escape in JSON."))?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => out.push(char::from(esc)),
                    }
                }
                other => out.push(char::from(other)),
            }
        }
        Err(invalid("Unterminated string in templates JSON."))
    }
}

fn push_json_field(out: &mut String, key: &str, value: &str, comma: bool) {
    out.push_str("    \"");
    out.push_str(key);
    out.push_str("\": \"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn response_code(response: Response) -> &'static str {
    match response {
        Response::Manual => "M",
        Response::Acknowledge => "A",
        Response::Reject => "R",
        Response::PartialFill => "P",
        Response::FullFill => "F",
    }
}

fn parse_response_code(code: &str) -> Response {
    match code {
        "A" => Response::Acknowledge,
        "R" => Response::Reject,
        "P" => Response::PartialFill,
        "F" => Response::FullFill,
        _ => Response::Manual,
    }
}

fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('|', "\\p")
}

fn unescape_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('p') => out.push('|'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ThemeId, WorkspaceLayout, decode_layout, encode_layout};
    use crate::model::blotter::{BlotterColumn, ColumnLayout};
    use crate::store::{Categories, Category};

    #[test]
    fn layout_keeps_the_category_set_and_maps_the_old_hide_hb_key() {
        let base = "dock=right\nblotter=1";
        let with_heartbeats = Categories::VIEW.with(Category::Heartbeat, true);
        for (extra, expected) in [
            ("", Categories::VIEW),
            ("\nhide_hb=1", Categories::VIEW),
            ("\nhide_hb=0", with_heartbeats),
            ("\ncategories=heartbeat", Categories::parse("heartbeat")),
            ("\ncategories=", Categories::parse("")),
            (
                "\nhide_hb=0\ncategories=application",
                Categories::parse("application"),
            ),
            ("\ncategories=admin\nhide_hb=1", Categories::parse("admin")),
        ] {
            let layout = decode_layout(None, "Old".into(), &format!("{base}{extra}"));
            assert_eq!(layout.categories, expected, "{extra:?}");
        }
        let saved = WorkspaceLayout {
            categories: Categories::parse("admin,heartbeat"),
            ..WorkspaceLayout::default()
        };
        let text = encode_layout(&saved);
        assert!(!text.contains("hide_hb"), "{text}");
        let reopened = decode_layout(None, "Saved".into(), &text);
        assert_eq!(reopened.categories, saved.categories);
    }

    #[test]
    fn layouts_from_before_docking_keep_their_dock_and_sizes() {
        use crate::model::dock::{DockPanel, Region, Splits};
        let old = "dock=bottom\nleft=300.0\nright=350.0\nbottom=200.0\nblotter=0\ntheme=light";
        let mut layout = decode_layout(None, "Old".into(), old);
        assert_eq!(
            layout.dock.place(DockPanel::Inspector).region,
            Region::Bottom
        );
        assert!(layout.dock.encode().ends_with("size:300.0,350.0,200.0"));
        assert!(!layout.show_blotter);
        layout.splits = Splits {
            side: 250.0,
            setup: 500.0,
            evidence: 410.0,
        };
        let reopened = decode_layout(None, "Old".into(), &encode_layout(&layout));
        assert_eq!(reopened, layout);

        layout.reset_panels();
        let fresh = super::WorkspaceLayout::default();
        assert_eq!((&layout.dock, layout.splits), (&fresh.dock, fresh.splits));
        assert_eq!(layout.theme, ThemeId::Light);
        assert!(!layout.show_blotter);
    }

    #[test]
    fn layout_round_trips_independent_order_and_message_widths() {
        let raw = "blotter_cols=symbol:110,quantity\ntimeline_cols=seq,symbol:145,kind";
        let saved = encode_layout(&decode_layout(None, "Custom".into(), raw));
        assert!(saved.contains(raw), "{saved}");
    }

    #[test]
    fn layout_keeps_blotter_columns_and_old_layouts_load_the_default() {
        let old = "dock=right\nleft=224.0\nright=350.0\nbottom=235.0\nblotter=1\ntab=sessions\nhide_hb=0\ntags=\ntheme=light";
        let layout = decode_layout(None, "Old".into(), old);
        assert_eq!(layout.blotter_columns, ColumnLayout::default());
        assert_eq!(layout.theme, ThemeId::Light);
        let mut columns = ColumnLayout::default();
        columns.set_visible(BlotterColumn::Time, false);
        columns.set_visible(BlotterColumn::OrderId, true);
        columns.shift(BlotterColumn::Status, true);
        let saved = WorkspaceLayout {
            blotter_columns: columns.clone(),
            ..WorkspaceLayout::default()
        };
        let reopened = decode_layout(None, "Saved".into(), &encode_layout(&saved));
        assert_eq!(reopened.blotter_columns, columns);
        for (value, expected) in [
            ("", ColumnLayout::default()),
            ("nope,also_nope", ColumnLayout::default()),
            ("text,text,zzz", ColumnLayout::parse("text,actions")),
        ] {
            let text = format!("{old}\nblotter_cols={value}");
            let layout = decode_layout(None, "Edited".into(), &text);
            assert_eq!(layout.blotter_columns, expected, "{value:?}");
        }
    }

    #[test]
    fn theme_keys_round_trip_and_old_keys_open_in_dark() {
        assert_eq!(
            ThemeId::ALL,
            [ThemeId::Dark, ThemeId::Light, ThemeId::MeadowJade]
        );
        assert_eq!(ThemeId::default(), ThemeId::Dark);
        for theme in ThemeId::ALL {
            assert_eq!(ThemeId::from_key(theme.key()), theme);
            let layout = WorkspaceLayout {
                theme,
                ..WorkspaceLayout::default()
            };
            let decoded = decode_layout(None, layout.name.clone(), &encode_layout(&layout));
            assert_eq!(decoded.theme, theme);
        }
        let cases = [
            ("dark", ThemeId::Dark),
            ("light", ThemeId::Light),
            (" light ", ThemeId::Light),
            ("meadow_jade", ThemeId::MeadowJade),
            (" meadow_jade ", ThemeId::MeadowJade),
            ("matte_emerald", ThemeId::Dark),
            ("matrix_neon", ThemeId::Dark),
            ("bloomberg_carbon", ThemeId::Dark),
            ("tokyo_midnight", ThemeId::Dark),
            ("crimson_tape", ThemeId::Dark),
            ("", ThemeId::Dark),
            ("garbage", ThemeId::Dark),
        ];
        for (key, expected) in cases {
            assert_eq!(ThemeId::from_key(key), expected, "key {key:?}");
        }
        assert_eq!(
            ThemeId::ALL.map(ThemeId::label),
            ["Dark", "Light", "Meadow Jade"]
        );
    }
}
