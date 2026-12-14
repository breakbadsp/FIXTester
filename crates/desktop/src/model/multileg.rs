use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use fix_codec::{GroupDef, Member, Message, UtcMillis, write_utc_timestamp};
use fix_dict::{Version, schema::FieldType, value::matches_type};
use serde::{Deserialize, Serialize};

use super::grouped::GROUP_ROWS_MAX;
use super::{Application, extract_customer, positive_decimal, wire_text};
use crate::{Result, invalid};

static MLEG_ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn fresh_multileg_id(time: UtcMillis) -> String {
    let seq = MLEG_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ML-{}-{seq}", time.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultilegAssetClass {
    #[default]
    Options,
    Futures,
}

impl MultilegAssetClass {
    pub fn parse_name(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "futures" | "fut" | "future" => Self::Futures,
            _ => Self::Options,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Options => "options",
            Self::Futures => "futures",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Options => "Options MLEG",
            Self::Futures => "Futures MLEG",
        }
    }

    pub const fn default_cfi(self) -> &'static str {
        match self {
            Self::Options => "OMXXXN",
            Self::Futures => "FMXXS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultilegAction {
    #[default]
    New,
    Replace,
    Cancel,
}

impl MultilegAction {
    pub fn parse_name(text: &str) -> Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "new" | "ab" => Ok(Self::New),
            "replace" | "rpl" | "ac" => Ok(Self::Replace),
            "cancel" | "cxl" | "f" => Ok(Self::Cancel),
            _ => Err(invalid(
                "Multileg action must be new (AB), replace (AC), or cancel (F).",
            )),
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Replace => "replace",
            Self::Cancel => "cancel",
        }
    }

    pub const fn msg_type(self) -> &'static str {
        match self {
            Self::New => "AB",
            Self::Replace => "AC",
            Self::Cancel => "F",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::New => "New (35=AB)",
            Self::Replace => "Replace (35=AC)",
            Self::Cancel => "Cancel (35=F)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegKind {
    #[default]
    Call,
    Put,
    Equity,
    Future,
}

impl LegKind {
    pub const fn cfi(self) -> &'static str {
        match self {
            Self::Call => "OCXXXX",
            Self::Put => "OPXXXX",
            Self::Equity => "ESXXXX",
            Self::Future => "FXXXXX",
        }
    }

    pub const fn security_type(self) -> &'static str {
        match self {
            Self::Call | Self::Put => "OPT",
            Self::Equity => "CS",
            Self::Future => "FUT",
        }
    }

    pub const fn is_option(self) -> bool {
        matches!(self, Self::Call | Self::Put)
    }

    pub const fn needs_maturity(self) -> bool {
        matches!(self, Self::Call | Self::Put | Self::Future)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Call => "Call",
            Self::Put => "Put",
            Self::Equity => "Stock",
            Self::Future => "Future",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultilegLeg {
    #[serde(default)]
    pub kind: LegKind,
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub maturity: String,
    #[serde(default)]
    pub strike: String,
    #[serde(default = "default_ratio")]
    pub ratio: String,
    #[serde(default = "default_leg_side")]
    pub side: String,
    #[serde(default)]
    pub position_effect: String,
    #[serde(default)]
    pub covered: String,
    #[serde(default)]
    pub leg_price: String,
    #[serde(default)]
    pub leg_exchange: String,
    #[serde(default)]
    pub leg_security_id: String,
    #[serde(default)]
    pub leg_id_source: String,
    #[serde(default)]
    pub leg_ref_id: String,
}

fn default_ratio() -> String {
    "1".into()
}

fn default_leg_side() -> String {
    "1".into()
}

impl Default for MultilegLeg {
    fn default() -> Self {
        Self {
            kind: LegKind::Call,
            symbol: String::new(),
            maturity: String::new(),
            strike: String::new(),
            ratio: "1".into(),
            side: "1".into(),
            position_effect: String::new(),
            covered: String::new(),
            leg_price: String::new(),
            leg_exchange: String::new(),
            leg_security_id: String::new(),
            leg_id_source: String::new(),
            leg_ref_id: String::new(),
        }
    }
}

impl MultilegLeg {
    pub fn option(kind: LegKind, side: &str, strike: &str, maturity: &str, ratio: &str) -> Self {
        Self {
            kind,
            maturity: maturity.into(),
            strike: strike.into(),
            ratio: ratio.into(),
            side: side.into(),
            position_effect: if kind.is_option() {
                "O".into()
            } else {
                String::new()
            },
            ..Self::default()
        }
    }

    pub fn future(symbol: &str, side: &str, maturity: &str, ratio: &str) -> Self {
        Self {
            kind: LegKind::Future,
            symbol: symbol.into(),
            maturity: maturity.into(),
            ratio: ratio.into(),
            side: side.into(),
            ..Self::default()
        }
    }

    fn fields(
        &self,
        version: Version,
        asset_class: MultilegAssetClass,
    ) -> Result<Vec<(u32, String)>> {
        if !wire_text(self.symbol.trim(), 64) {
            return Err(invalid("Enter a leg symbol (tag 600)."));
        }
        if !positive_decimal(self.ratio.trim()) {
            return Err(invalid("Enter a positive leg ratio (tag 623)."));
        }
        let side = self.side.trim();
        if !matches!(side, "1" | "2") {
            return Err(invalid(
                "Select Buy (1) or Sell (2) for leg side (tag 624).",
            ));
        }
        let mut fields = vec![
            (600, self.symbol.trim().to_owned()),
            (608, self.kind.cfi().into()),
            (623, self.ratio.trim().to_owned()),
            (624, side.to_owned()),
        ];
        if version == Version::Fix44 {
            fields.push((609, self.kind.security_type().into()));
        }
        self.append_derivative_fields(version, &mut fields)?;
        self.append_optional_leg_fields(asset_class, &mut fields)?;
        Ok(fields)
    }

    fn append_derivative_fields(
        &self,
        version: Version,
        fields: &mut Vec<(u32, String)>,
    ) -> Result<()> {
        if self.kind.needs_maturity() {
            let mat = self.maturity.trim();
            let maturity_tag = maturity_tag_for(version, mat)?;
            fields.push((maturity_tag, mat.to_owned()));
        }
        if self.kind.is_option() {
            let strike = self.strike.trim();
            if !positive_decimal(strike) {
                return Err(invalid("Enter a positive option strike (tag 612)."));
            }
            fields.push((612, strike.to_owned()));
        }
        Ok(())
    }

    fn append_optional_leg_fields(
        &self,
        asset_class: MultilegAssetClass,
        fields: &mut Vec<(u32, String)>,
    ) -> Result<()> {
        if asset_class == MultilegAssetClass::Options && self.kind.is_option() {
            let pos = self.position_effect.trim();
            if !pos.is_empty() {
                if !matches!(pos, "O" | "C") {
                    return Err(invalid(
                        "LegPositionEffect (564) must be O (Open) or C (Close).",
                    ));
                }
                fields.push((564, pos.to_owned()));
            }
            let cov = self.covered.trim();
            if !cov.is_empty() {
                if !matches!(cov, "0" | "1") {
                    return Err(invalid("LegCoveredOrUncovered (565) must be 0 or 1."));
                }
                fields.push((565, cov.to_owned()));
            }
        }
        if !self.leg_price.trim().is_empty() {
            let px = self.leg_price.trim();
            if px.len() > 24 || !matches_type(FieldType::Price, px.as_bytes()) {
                return Err(invalid("Enter a valid decimal LegPrice (tag 566)."));
            }
            fields.push((566, px.to_owned()));
        }
        for (tag, val, name) in [
            (602, self.leg_security_id.trim(), "LegSecurityID (602)"),
            (603, self.leg_id_source.trim(), "LegSecurityIDSource (603)"),
            (616, self.leg_exchange.trim(), "LegSecurityExchange (616)"),
            (654, self.leg_ref_id.trim(), "LegRefID (654)"),
        ] {
            if !val.is_empty() {
                if !wire_text(val, 64) {
                    return Err(invalid(format!("Enter printable ASCII for {name}.")));
                }
                fields.push((tag, val.to_owned()));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultilegTicket {
    #[serde(default)]
    pub action: MultilegAction,
    #[serde(default)]
    pub asset_class: MultilegAssetClass,
    #[serde(default)]
    pub original: String,
    #[serde(default)]
    pub order_id: String,
    #[serde(default)]
    pub symbol: String,
    #[serde(default = "default_strategy_side")]
    pub side: String,
    #[serde(default = "default_qty")]
    pub quantity: String,
    #[serde(default = "default_ord_type")]
    pub order_type: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub stop_price: String,
    #[serde(default)]
    pub time_in_force: String,
    #[serde(default)]
    pub expire_date: String,
    #[serde(default)]
    pub cfi: String,
    #[serde(default)]
    pub strategy_sub_type: String,
    #[serde(default)]
    pub rpt_type_req: String,
    #[serde(default)]
    pub handl_inst: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub order_capacity: String,
    #[serde(default)]
    pub position_effect: String,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub ex_destination: String,
    #[serde(default)]
    pub security_exchange: String,
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub legs: Vec<MultilegLeg>,
}

fn default_strategy_side() -> String {
    "B".into()
}

fn default_qty() -> String {
    "1".into()
}

fn default_ord_type() -> String {
    "2".into()
}

impl Default for MultilegTicket {
    fn default() -> Self {
        Self::default_for(MultilegAssetClass::Options)
    }
}

pub const OPTIONS_PRESETS: &[(&str, &str)] = &[
    ("vertical_call", "Vertical Call"),
    ("straddle", "Straddle"),
    ("strangle", "Strangle"),
    ("butterfly", "Butterfly"),
    ("iron_condor", "Iron Condor"),
    ("covered_call", "Covered Call (Opt+Stk)"),
];

pub const FUTURES_PRESETS: &[(&str, &str)] = &[
    ("calendar_spread", "Calendar Spread"),
    ("futures_butterfly", "Butterfly"),
    ("futures_condor", "Condor"),
    ("inter_commodity", "Inter-Commodity"),
    ("strip_4q", "4-Quarter Strip"),
];

impl MultilegTicket {
    pub fn default_for(asset_class: MultilegAssetClass) -> Self {
        match asset_class {
            MultilegAssetClass::Options => Self {
                action: MultilegAction::New,
                asset_class,
                original: String::new(),
                order_id: String::new(),
                symbol: "AAPL".into(),
                side: "1".into(),
                quantity: "1".into(),
                order_type: "2".into(),
                price: "2.50".into(),
                stop_price: String::new(),
                time_in_force: "0".into(),
                expire_date: String::new(),
                cfi: String::new(),
                strategy_sub_type: "VERT".into(),
                rpt_type_req: "1".into(),
                handl_inst: "1".into(),
                account: String::new(),
                order_capacity: "A".into(),
                position_effect: String::new(),
                currency: String::new(),
                ex_destination: String::new(),
                security_exchange: String::new(),
                customer: String::new(),
                text: String::new(),
                legs: vec![
                    MultilegLeg {
                        symbol: "AAPL".into(),
                        ..MultilegLeg::option(LegKind::Call, "1", "190", "20270115", "1")
                    },
                    MultilegLeg {
                        symbol: "AAPL".into(),
                        ..MultilegLeg::option(LegKind::Call, "2", "200", "20270115", "1")
                    },
                ],
            },
            MultilegAssetClass::Futures => Self {
                action: MultilegAction::New,
                asset_class,
                original: String::new(),
                order_id: String::new(),
                symbol: "ES-SPREAD".into(),
                side: "B".into(),
                quantity: "1".into(),
                order_type: "2".into(),
                price: "-0.25".into(),
                stop_price: String::new(),
                time_in_force: "0".into(),
                expire_date: String::new(),
                cfi: String::new(),
                strategy_sub_type: "SP".into(),
                rpt_type_req: String::new(),
                handl_inst: "1".into(),
                account: String::new(),
                order_capacity: String::new(),
                position_effect: String::new(),
                currency: String::new(),
                ex_destination: String::new(),
                security_exchange: String::new(),
                customer: String::new(),
                text: String::new(),
                legs: vec![
                    MultilegLeg::future("ES", "1", "202703", "1"),
                    MultilegLeg::future("ES", "2", "202706", "1"),
                ],
            },
        }
    }

    pub fn apply_preset(&mut self, preset: &str) {
        let base_sym = if self.symbol.trim().is_empty() {
            if self.asset_class == MultilegAssetClass::Options {
                "AAPL".to_owned()
            } else {
                "ES".to_owned()
            }
        } else {
            self.symbol.trim().to_owned()
        };
        if !self.apply_options_preset(preset, &base_sym) {
            self.apply_futures_preset(preset);
        }
    }

    fn apply_options_preset(&mut self, preset: &str, base_sym: &str) -> bool {
        match preset {
            "vertical_call" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "VERT".into();
                self.price = "2.50".into();
                self.legs = vec![
                    opt_leg(base_sym, LegKind::Call, "1", "190", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Call, "2", "200", "20270115", "1"),
                ];
            }
            "straddle" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "STDL".into();
                self.price = "8.40".into();
                self.legs = vec![
                    opt_leg(base_sym, LegKind::Call, "1", "195", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Put, "1", "195", "20270115", "1"),
                ];
            }
            "strangle" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "STGL".into();
                self.price = "4.20".into();
                self.legs = vec![
                    opt_leg(base_sym, LegKind::Call, "1", "205", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Put, "1", "185", "20270115", "1"),
                ];
            }
            "butterfly" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "BFLY".into();
                self.price = "1.15".into();
                self.legs = vec![
                    opt_leg(base_sym, LegKind::Call, "1", "190", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Call, "2", "195", "20270115", "2"),
                    opt_leg(base_sym, LegKind::Call, "1", "200", "20270115", "1"),
                ];
            }
            "iron_condor" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "COND".into();
                self.price = "-1.85".into();
                self.legs = vec![
                    opt_leg(base_sym, LegKind::Put, "1", "180", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Put, "2", "185", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Call, "2", "205", "20270115", "1"),
                    opt_leg(base_sym, LegKind::Call, "1", "210", "20270115", "1"),
                ];
            }
            "covered_call" => {
                self.asset_class = MultilegAssetClass::Options;
                self.strategy_sub_type = "CVRD".into();
                self.price = "191.20".into();
                let mut stock = opt_leg(base_sym, LegKind::Equity, "1", "", "", "100");
                stock.leg_price = "195.00".into();
                self.legs = vec![
                    stock,
                    opt_leg(base_sym, LegKind::Call, "2", "200", "20270115", "1"),
                ];
            }
            _ => return false,
        }
        true
    }

    fn apply_futures_preset(&mut self, preset: &str) {
        match preset {
            "calendar_spread" => {
                self.asset_class = MultilegAssetClass::Futures;
                self.strategy_sub_type = "SP".into();
                self.price = "-0.25".into();
                self.legs = vec![
                    MultilegLeg::future("ES", "1", "202703", "1"),
                    MultilegLeg::future("ES", "2", "202706", "1"),
                ];
            }
            "futures_butterfly" => {
                self.asset_class = MultilegAssetClass::Futures;
                self.strategy_sub_type = "BF".into();
                self.price = "0.50".into();
                self.legs = vec![
                    MultilegLeg::future("ES", "1", "202703", "1"),
                    MultilegLeg::future("ES", "2", "202706", "2"),
                    MultilegLeg::future("ES", "1", "202709", "1"),
                ];
            }
            "futures_condor" => {
                self.asset_class = MultilegAssetClass::Futures;
                self.strategy_sub_type = "CF".into();
                self.price = "0.00".into();
                self.legs = vec![
                    MultilegLeg::future("ES", "1", "202703", "1"),
                    MultilegLeg::future("ES", "2", "202706", "1"),
                    MultilegLeg::future("ES", "2", "202709", "1"),
                    MultilegLeg::future("ES", "1", "202712", "1"),
                ];
            }
            "inter_commodity" => {
                self.asset_class = MultilegAssetClass::Futures;
                self.strategy_sub_type = "IC".into();
                self.symbol = "ZN-ZB".into();
                self.price = "-1.50".into();
                self.legs = vec![
                    MultilegLeg::future("ZN", "1", "202703", "2"),
                    MultilegLeg::future("ZB", "2", "202703", "1"),
                ];
            }
            "strip_4q" => {
                self.asset_class = MultilegAssetClass::Futures;
                self.strategy_sub_type = "ST".into();
                self.price = "5420.00".into();
                self.legs = vec![
                    MultilegLeg::future("ES", "1", "202703", "1"),
                    MultilegLeg::future("ES", "1", "202706", "1"),
                    MultilegLeg::future("ES", "1", "202709", "1"),
                    MultilegLeg::future("ES", "1", "202712", "1"),
                ];
            }
            _ => {}
        }
    }

    pub fn from_sent(
        action: MultilegAction,
        version: Version,
        message: Message<'_>,
    ) -> Result<Self> {
        let fields = message.fields();
        let val = |tag: u32| {
            fields
                .get(tag)
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .unwrap_or_default()
                .to_owned()
        };
        let src_kind = std::str::from_utf8(message.msg_type()).unwrap_or("AB");
        let legs = decode_legs(version, src_kind, fields);
        let cfi = val(461);
        let asset_class = infer_asset_class(&cfi, &legs);
        let side = match val(54).as_str() {
            "1" | "2" | "B" | "C" => val(54),
            _ => if asset_class == MultilegAssetClass::Futures {
                "B"
            } else {
                "1"
            }
            .into(),
        };
        let order_type = match val(40).as_str() {
            "1" | "2" | "3" | "4" => val(40),
            _ => "2".into(),
        };
        Ok(Self {
            action,
            asset_class,
            original: val(11),
            order_id: val(37),
            symbol: val(55),
            side,
            quantity: val(38),
            order_type,
            price: val(44),
            stop_price: val(99),
            time_in_force: val(59),
            expire_date: val(432),
            cfi,
            strategy_sub_type: val(762),
            rpt_type_req: val(563),
            handl_inst: val(21),
            account: val(1),
            order_capacity: val(528),
            position_effect: val(77),
            currency: val(15),
            ex_destination: val(100),
            security_exchange: val(207),
            customer: extract_customer(version, message),
            text: val(58),
            legs,
        })
    }

    pub fn validate(&self, version: Version) -> Result<()> {
        if version == Version::Fix42 {
            return Err(invalid(
                "Multileg orders (35=AB / 35=AC) require FIX 4.3 or FIX 4.4.",
            ));
        }
        if !wire_text(self.symbol.trim(), 64) {
            return Err(invalid("Enter a strategy symbol (tag 55)."));
        }
        if !matches!(self.side.trim(), "1" | "2" | "B" | "C") {
            return Err(invalid("Select a valid strategy Side (54: 1, 2, B, or C)."));
        }
        if self.action != MultilegAction::New && !wire_text(self.original.trim(), 128) {
            return Err(invalid("Enter the original ClOrdID (tag 41)."));
        }
        if !positive_decimal(self.quantity.trim()) {
            return Err(invalid("Enter a positive strategy quantity (tag 38)."));
        }
        if self.action != MultilegAction::Cancel {
            self.validate_pricing_and_legs(version)?;
        }
        let cfi = self.cfi.trim();
        let cfi_valid = cfi.is_empty()
            || ((5..=6).contains(&cfi.len()) && cfi.bytes().all(|b| b.is_ascii_uppercase()));
        if !cfi_valid {
            return Err(invalid(
                "Strategy CFI override (461) must be 5 or 6 uppercase ASCII letters.",
            ));
        }
        Ok(())
    }

    fn validate_pricing_and_legs(&self, version: Version) -> Result<()> {
        let ord_type = self.order_type.trim();
        if !matches!(ord_type, "1" | "2" | "3" | "4") {
            return Err(invalid(
                "Select OrdType (40: Market, Limit, Stop, or StopLimit).",
            ));
        }
        if matches!(ord_type, "2" | "4") {
            let px = self.price.trim();
            if px.is_empty() || px.len() > 24 || !matches_type(FieldType::Price, px.as_bytes()) {
                return Err(invalid(
                    "Enter a decimal net limit price (tag 44 — negative/zero allowed for spreads).",
                ));
            }
        }
        if matches!(ord_type, "3" | "4") {
            let stop = self.stop_price.trim();
            if stop.is_empty()
                || stop.len() > 24
                || !matches_type(FieldType::Price, stop.as_bytes())
            {
                return Err(invalid("Enter a decimal StopPx (tag 99)."));
            }
        }
        if self.time_in_force.trim() == "6" {
            let exp = self.expire_date.trim();
            if exp.len() != 8 || !matches_type(FieldType::LocalMktDate, exp.as_bytes()) {
                return Err(invalid("Enter ExpireDate (432) as YYYYMMDD for GTD."));
            }
        }
        if !(2..=GROUP_ROWS_MAX).contains(&self.legs.len()) {
            return Err(invalid("Enter 2 to 16 legs for a multileg order."));
        }
        for (idx, leg) in self.legs.iter().enumerate() {
            leg.fields(version, self.asset_class)
                .map_err(|err| invalid(format!("Leg {}. {err}", idx + 1)))?;
        }
        Ok(())
    }

    pub fn effective_cfi(&self) -> String {
        let cfi = self.cfi.trim();
        if !cfi.is_empty() {
            return cfi.to_owned();
        }
        if self.asset_class == MultilegAssetClass::Futures
            && self.legs.iter().all(|l| l.kind == LegKind::Future)
        {
            "FMXXS".into()
        } else {
            self.asset_class.default_cfi().into()
        }
    }

    pub fn wire_preview(&self, version: Version, additional: &str) -> String {
        let mut parts = vec![
            format!("8={}", version.begin_string()),
            format!("35={}", self.action.msg_type()),
            "11=<auto>".into(),
        ];
        if self.action != MultilegAction::New && !self.original.trim().is_empty() {
            parts.push(format!("41={}", self.original.trim()));
        }
        if !self.symbol.trim().is_empty() {
            parts.push(format!("55={}", self.symbol.trim()));
        }
        parts.push("167=MLEG".into());
        parts.push(format!("461={}", self.effective_cfi()));
        if version == Version::Fix44 && !self.strategy_sub_type.trim().is_empty() {
            parts.push(format!("762={}", self.strategy_sub_type.trim()));
        }
        parts.push(format!("54={}", self.side.trim()));
        if !self.quantity.trim().is_empty() {
            parts.push(format!("38={}", self.quantity.trim()));
        }
        if self.action != MultilegAction::Cancel {
            parts.push(format!("40={}", self.order_type.trim()));
            if matches!(self.order_type.trim(), "2" | "4") && !self.price.trim().is_empty() {
                parts.push(format!("44={}", self.price.trim()));
            }
            if matches!(self.order_type.trim(), "3" | "4") && !self.stop_price.trim().is_empty() {
                parts.push(format!("99={}", self.stop_price.trim()));
            }
            if !self.rpt_type_req.trim().is_empty() {
                parts.push(format!("563={}", self.rpt_type_req.trim()));
            }
            parts.push(format!("555={}", self.legs.len()));
            for leg in &self.legs {
                let mut leg_s = format!("600={}|608={}", leg.symbol.trim(), leg.kind.cfi());
                if !leg.maturity.trim().is_empty() && leg.kind.needs_maturity() {
                    let _ = write!(leg_s, "|610={}", leg.maturity.trim());
                }
                if leg.kind.is_option() && !leg.strike.trim().is_empty() {
                    let _ = write!(leg_s, "|612={}", leg.strike.trim());
                }
                let _ = write!(leg_s, "|623={}|624={}", leg.ratio.trim(), leg.side.trim());
                if self.asset_class == MultilegAssetClass::Options
                    && leg.kind.is_option()
                    && !leg.position_effect.trim().is_empty()
                {
                    let _ = write!(leg_s, "|564={}", leg.position_effect.trim());
                }
                parts.push(leg_s);
            }
        }
        let extra = additional.trim();
        if !extra.is_empty() {
            parts.push(extra.to_owned());
        }
        parts.join(" | ")
    }

    pub fn application_with_additional(
        &self,
        version: Version,
        id: String,
        time: UtcMillis,
        additional: &str,
    ) -> Result<Application> {
        self.validate(version)?;
        let app = match self.action {
            MultilegAction::Cancel => self.build_cancel(version, id, time)?,
            MultilegAction::New | MultilegAction::Replace => {
                self.build_new_or_replace(version, id, time)?
            }
        };
        app.with_additional_tags(additional)
    }

    fn build_cancel(&self, version: Version, id: String, time: UtcMillis) -> Result<Application> {
        let mut ts = [0u8; 21];
        let now_str = String::from_utf8_lossy(write_utc_timestamp(time, &mut ts)).into_owned();
        let mut fields = vec![
            (11, id),
            (41, self.original.trim().to_owned()),
            (55, self.symbol.trim().to_owned()),
            (167, "MLEG".into()),
            (461, self.effective_cfi()),
            (54, self.side.trim().to_owned()),
            (60, now_str),
            (38, self.quantity.trim().to_owned()),
        ];
        if !self.order_id.trim().is_empty() {
            fields.push((37, self.order_id.trim().to_owned()));
        }
        if !self.account.trim().is_empty() {
            fields.push((1, self.account.trim().to_owned()));
        }
        if !self.text.trim().is_empty() {
            fields.push((58, self.text.trim().to_owned()));
        }
        append_parties_if_set(&self.customer, &mut fields);
        Application::new(version, "F", fields)
    }

    fn build_new_or_replace(
        &self,
        version: Version,
        id: String,
        time: UtcMillis,
    ) -> Result<Application> {
        let kind = self.action.msg_type();
        let group = mleg_group(version, kind)?;
        let mut ts = [0u8; 21];
        let now_str = String::from_utf8_lossy(write_utc_timestamp(time, &mut ts)).into_owned();
        let mut fields = vec![(11, id)];
        if self.action == MultilegAction::Replace {
            fields.push((41, self.original.trim().to_owned()));
            if !self.order_id.trim().is_empty() {
                fields.push((37, self.order_id.trim().to_owned()));
            }
        }
        self.append_top_level_fields(version, now_str, &mut fields);
        append_parties_if_set(&self.customer, &mut fields);
        fields.push((555, self.legs.len().to_string()));
        for (idx, leg) in self.legs.iter().enumerate() {
            let values = leg
                .fields(version, self.asset_class)
                .map_err(|err| invalid(format!("Leg {}. {err}", idx + 1)))?;
            append_ordered_entry(group, &mut fields, values)?;
        }
        Application::new(version, kind, fields)
    }

    fn append_top_level_fields(
        &self,
        version: Version,
        now_str: String,
        fields: &mut Vec<(u32, String)>,
    ) {
        let handl = self.handl_inst.trim();
        if !handl.is_empty() {
            fields.push((21, handl.to_owned()));
        } else if version == Version::Fix43 {
            fields.push((21, "1".into()));
        }
        fields.extend([
            (55, self.symbol.trim().to_owned()),
            (167, "MLEG".into()),
            (461, self.effective_cfi()),
            (54, self.side.trim().to_owned()),
            (60, now_str),
            (38, self.quantity.trim().to_owned()),
            (40, self.order_type.trim().to_owned()),
        ]);
        if matches!(self.order_type.trim(), "2" | "4") {
            fields.push((44, self.price.trim().to_owned()));
        }
        if matches!(self.order_type.trim(), "3" | "4") {
            fields.push((99, self.stop_price.trim().to_owned()));
        }
        if !self.time_in_force.trim().is_empty() {
            fields.push((59, self.time_in_force.trim().to_owned()));
            if self.time_in_force.trim() == "6" && !self.expire_date.trim().is_empty() {
                fields.push((432, self.expire_date.trim().to_owned()));
            }
        }
        if version == Version::Fix44 && !self.strategy_sub_type.trim().is_empty() {
            fields.push((762, self.strategy_sub_type.trim().to_owned()));
        }
        for (tag, val) in [
            (563, self.rpt_type_req.trim()),
            (1, self.account.trim()),
            (528, self.order_capacity.trim()),
            (77, self.position_effect.trim()),
            (15, self.currency.trim()),
            (100, self.ex_destination.trim()),
            (207, self.security_exchange.trim()),
            (58, self.text.trim()),
        ] {
            if !val.is_empty() {
                fields.push((tag, val.to_owned()));
            }
        }
    }
}

fn opt_leg(
    symbol: &str,
    kind: LegKind,
    side: &str,
    strike: &str,
    maturity: &str,
    ratio: &str,
) -> MultilegLeg {
    MultilegLeg {
        symbol: symbol.into(),
        ..MultilegLeg::option(kind, side, strike, maturity, ratio)
    }
}

fn maturity_tag_for(version: Version, maturity: &str) -> Result<u32> {
    let bytes = maturity.as_bytes();
    if version == Version::Fix43 {
        match bytes.len() {
            6 if matches_type(FieldType::MonthYear, bytes) => Ok(610),
            8 if matches_type(FieldType::LocalMktDate, bytes) => Ok(611),
            _ => Err(invalid("Enter FIX 4.3 leg maturity as YYYYMM or YYYYMMDD.")),
        }
    } else if matches_type(FieldType::MonthYear, bytes) {
        Ok(610)
    } else {
        Err(invalid(
            "Enter leg maturity as YYYYMM, YYYYMMDD, or YYYYMMwN.",
        ))
    }
}

fn append_parties_if_set(customer: &str, fields: &mut Vec<(u32, String)>) {
    let cust = customer.trim();
    if !cust.is_empty() {
        fields.extend([
            (453, "1".into()),
            (448, cust.to_owned()),
            (447, "D".into()),
            (452, "3".into()),
        ]);
    }
}

fn mleg_group(version: Version, kind: &str) -> Result<&'static GroupDef<'static>> {
    version
        .dictionary()
        .message(kind)
        .and_then(|msg| msg.body.groups.iter().find(|g| g.count_tag == 555))
        .copied()
        .ok_or_else(|| {
            invalid(format!(
                "MsgType {kind} is unavailable for this FIX version."
            ))
        })
}

fn append_ordered_entry(
    group: &GroupDef<'_>,
    output: &mut Vec<(u32, String)>,
    mut entry: Vec<(u32, String)>,
) -> Result<()> {
    for member in group.members {
        if let Member::Field(tag) = member
            && let Some(idx) = entry.iter().position(|(num, _)| num == tag)
        {
            output.push(entry.swap_remove(idx));
        }
    }
    if entry.is_empty() {
        Ok(())
    } else {
        Err(invalid("A leg field is unavailable for this FIX version."))
    }
}

fn decode_legs(
    version: Version,
    msg_type: &str,
    fields: fix_codec::Fields<'_>,
) -> Vec<MultilegLeg> {
    let Some(def) = version.dictionary().group(msg_type, 555) else {
        return Vec::new();
    };
    let Ok(Some(group)) = fields.group(def) else {
        return Vec::new();
    };
    group
        .entries()
        .map(|entry| {
            let get = |t: u32| {
                entry
                    .get(t)
                    .and_then(|raw| std::str::from_utf8(raw).ok())
                    .unwrap_or_default()
                    .to_owned()
            };
            let cfi = get(608);
            let sec_type = get(609);
            let strike = get(612);
            let kind = if cfi.starts_with("OC") {
                LegKind::Call
            } else if cfi.starts_with("OP") {
                LegKind::Put
            } else if sec_type == "CS" || cfi.starts_with("ES") {
                LegKind::Equity
            } else if sec_type == "FUT" || cfi.starts_with('F') {
                LegKind::Future
            } else if !strike.is_empty() {
                LegKind::Call
            } else {
                LegKind::Future
            };
            let maturity = {
                let m610 = get(610);
                if m610.is_empty() { get(611) } else { m610 }
            };
            MultilegLeg {
                kind,
                symbol: get(600),
                maturity,
                strike,
                ratio: {
                    let r = get(623);
                    if r.is_empty() { "1".into() } else { r }
                },
                side: match get(624).as_str() {
                    "2" => "2".into(),
                    _ => "1".into(),
                },
                position_effect: get(564),
                covered: get(565),
                leg_price: get(566),
                leg_exchange: get(616),
                leg_security_id: get(602),
                leg_id_source: get(603),
                leg_ref_id: get(654),
            }
        })
        .collect()
}

pub fn infer_asset_class(cfi: &str, legs: &[MultilegLeg]) -> MultilegAssetClass {
    if legs
        .iter()
        .any(|l| l.kind.is_option() || l.kind == LegKind::Equity)
    {
        return MultilegAssetClass::Options;
    }
    if cfi.starts_with("FM") || legs.iter().all(|l| l.kind == LegKind::Future) && !legs.is_empty() {
        return MultilegAssetClass::Futures;
    }
    MultilegAssetClass::Options
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use fix_codec::{Decoder, Encoder};
    use fix_dict::{Strictness, ValidationErrors, VenueDictionary, validate};

    use super::*;
    use crate::model::{FIELDS_MAX, MESSAGE_MAX};

    fn encode_and_validate_strict(version: Version, app: &Application) -> Vec<u8> {
        let mut encoder = Encoder::new(MESSAGE_MAX);
        let mut body = encoder.start(app.kind.as_bytes());
        body.field(49, b"BUY");
        body.field(56, b"SELL");
        body.field(34, b"2");
        body.field(52, b"20261214-10:00:00.000");
        for (t, v) in &app.fields {
            body.field(*t, v.as_bytes());
        }
        let wire = body
            .finish(version.begin_string().as_bytes())
            .unwrap()
            .to_vec();
        let mut decoder = Decoder::new(FIELDS_MAX);
        let msg = decoder.decode(&wire).unwrap();
        let venue = VenueDictionary::standard(version);
        let mut errors = ValidationErrors::new();
        validate(&venue, &msg, Strictness::STRICT, &mut errors).unwrap_or_else(|e| {
            panic!(
                "strict validation failed for {} in {version:?}: {:?}",
                app.kind,
                e.as_slice()
            )
        });
        wire
    }

    #[test]
    fn options_and_futures_presets_pass_strict_fix43_and_fix44_validation() {
        for version in [Version::Fix43, Version::Fix44] {
            for &(preset, _) in OPTIONS_PRESETS {
                let mut ticket = MultilegTicket::default_for(MultilegAssetClass::Options);
                ticket.apply_preset(preset);
                let app = ticket
                    .application_with_additional(
                        version,
                        "ML-OPT-1".into(),
                        UtcMillis(1_700_000_000_000),
                        "",
                    )
                    .unwrap();
                assert_eq!(app.kind, "AB");
                encode_and_validate_strict(version, &app);
            }
            for &(preset, _) in FUTURES_PRESETS {
                let mut ticket = MultilegTicket::default_for(MultilegAssetClass::Futures);
                ticket.apply_preset(preset);
                let app = ticket
                    .application_with_additional(
                        version,
                        "ML-FUT-1".into(),
                        UtcMillis(1_700_000_000_000),
                        "",
                    )
                    .unwrap();
                assert_eq!(app.kind, "AB");
                encode_and_validate_strict(version, &app);
            }
        }
    }

    #[test]
    fn options_and_futures_round_trip_replace_ac_and_cancel_f() {
        for (version, asset_class, preset) in [
            (Version::Fix44, MultilegAssetClass::Options, "covered_call"),
            (Version::Fix43, MultilegAssetClass::Options, "straddle"),
            (
                Version::Fix44,
                MultilegAssetClass::Futures,
                "calendar_spread",
            ),
            (
                Version::Fix43,
                MultilegAssetClass::Futures,
                "futures_butterfly",
            ),
        ] {
            let mut new_ticket = MultilegTicket::default_for(asset_class);
            new_ticket.apply_preset(preset);
            new_ticket.account = "ACC-ML".into();
            new_ticket.customer = "CUST-ML".into();
            let ab = new_ticket
                .application_with_additional(
                    version,
                    "ML-ORIG".into(),
                    UtcMillis(1_700_000_000_000),
                    "",
                )
                .unwrap();
            let new_wire = encode_and_validate_strict(version, &ab);

            let mut decoder = Decoder::new(FIELDS_MAX);
            let new_msg = decoder.decode(&new_wire).unwrap();

            // Replace (35=AC) preserves asset class, legs, account, and customer.
            let mut rpl =
                MultilegTicket::from_sent(MultilegAction::Replace, version, new_msg).unwrap();
            assert_eq!(rpl.asset_class, asset_class);
            assert_eq!(rpl.original, "ML-ORIG");
            assert_eq!(rpl.legs.len(), new_ticket.legs.len());
            assert_eq!(rpl.account, "ACC-ML");
            assert_eq!(rpl.customer, "CUST-ML");
            rpl.price = "-0.75".into();
            rpl.quantity = "5".into();
            let ac = rpl
                .application_with_additional(
                    version,
                    "ML-RPL".into(),
                    UtcMillis(1_700_000_001_000),
                    "",
                )
                .unwrap();
            assert_eq!(ac.kind, "AC");
            let rpl_wire = encode_and_validate_strict(version, &ac);

            // Cancel (35=F) from the replaced AC message also passes strict FIX validation.
            let rpl_msg = decoder.decode(&rpl_wire).unwrap();
            let cxl = MultilegTicket::from_sent(MultilegAction::Cancel, version, rpl_msg).unwrap();
            assert_eq!(cxl.original, "ML-RPL");
            assert_eq!(cxl.asset_class, asset_class);
            let f = cxl
                .application_with_additional(
                    version,
                    "ML-CXL".into(),
                    UtcMillis(1_700_000_002_000),
                    "",
                )
                .unwrap();
            assert_eq!(f.kind, "F");
            encode_and_validate_strict(version, &f);
        }
    }

    #[test]
    fn rejects_fix42_and_missing_required_fields() {
        let ticket = MultilegTicket::default_for(MultilegAssetClass::Options);
        assert!(ticket.validate(Version::Fix42).is_err());

        let mut bad_opt = MultilegTicket::default_for(MultilegAssetClass::Options);
        bad_opt.legs[0].strike.clear();
        assert!(bad_opt.validate(Version::Fix44).is_err());

        let mut bad_rpl = MultilegTicket::default_for(MultilegAssetClass::Futures);
        bad_rpl.action = MultilegAction::Replace;
        bad_rpl.original.clear();
        assert!(bad_rpl.validate(Version::Fix44).is_err());
    }
}
