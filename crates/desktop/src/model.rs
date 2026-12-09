mod additional;
pub mod execution;
pub mod grouped;
pub mod inspect;
pub mod templates;

pub use additional::ADDITIONAL_TAGS_ERROR_PREFIX;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use fix_codec::{Fields, Message, UtcMillis, tag, write_utc_timestamp};
use fix_dict::{
    Version,
    schema::{Dictionary, FieldType},
    value::matches_type,
};
use fix_session::Role;

use crate::{Result, invalid};

pub const MESSAGE_MAX: usize = 16 * 1024;
pub const FIELDS_MAX: usize = 256;
pub const SESSIONS_MAX: usize = 8;
pub const TEXT_MAX: usize = 1024;

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub version: Version,
    pub sender: String,
    pub target: String,
    pub role: Role,
    pub address: SocketAddr,
    pub heartbeat: u16,
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        if !wire_text(&self.name, 80)
            || !wire_text(&self.sender, 64)
            || !wire_text(&self.target, 64)
            || self.sender == self.target
        {
            return Err(invalid(
                "Enter a name and two different CompIDs in printable ASCII.",
            ));
        }
        if self.address.port() == 0 || !(1..=3600).contains(&self.heartbeat) {
            return Err(invalid(
                "Enter a nonzero port and a heartbeat from 1 to 3600 seconds.",
            ));
        }
        Ok(())
    }
}

pub fn now() -> UtcMillis {
    UtcMillis(
        u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or_default(),
    )
}

fn wire_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| (32..=126).contains(&b))
}

#[derive(Debug)]
pub struct Application {
    pub(crate) version: Version,
    pub(crate) kind: String,
    pub(crate) fields: Vec<(u32, String)>,
}

impl Application {
    pub fn tags(version: Version, kind: &str, text: &str) -> Result<Self> {
        if text.len() > MESSAGE_MAX {
            return Err(invalid("The tag editor exceeds 16 KiB."));
        }
        let fields = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let (tag, value) = line
                    .split_once('=')
                    .ok_or_else(|| invalid("Use one Tag=Value pair per line."))?;
                let tag = tag
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| invalid("Enter a numeric tag."))?;
                Ok((tag, value.to_owned()))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::new(version, kind, fields)
    }

    fn new(version: Version, kind: &str, fields: Vec<(u32, String)>) -> Result<Self> {
        let dict = version.dictionary();
        if kind.is_empty()
            || kind.len() > 16
            || !kind.bytes().all(|b| b.is_ascii_alphanumeric())
            || tag::msg_type::is_admin(kind.as_bytes())
        {
            return Err(invalid(
                "Enter an application MsgType with 1 to 16 letters or digits.",
            ));
        }
        if fields.len() > FIELDS_MAX - 8 {
            return Err(invalid("The message has too many fields."));
        }
        for (number, value) in &fields {
            if reserved(dict, *number) {
                return Err(invalid(format!(
                    "Tag {number} is reserved or requires a length/data pair."
                )));
            }
            if !wire_text(value, TEXT_MAX) {
                return Err(invalid(format!(
                    "Enter 1 to {TEXT_MAX} printable ASCII characters for tag {number}."
                )));
            }
        }
        Ok(Self {
            version,
            kind: kind.to_owned(),
            fields,
        })
    }
}

fn reserved(dict: &Dictionary, number: u32) -> bool {
    number == 0
        || dict.header.contains(number)
        || dict.trailer.contains(number)
        || tag::DATA_FIELDS
            .iter()
            .any(|&(length, data)| number == length || number == data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderKind {
    New,
    Replace,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderValues {
    pub symbol: String,
    pub side: String,
    pub order_type: String,
    pub quantity: String,
    pub price: String,
    pub stop_price: String,
    pub time_in_force: String,
    pub expire_date: String,
    pub customer: String,
    pub optional: BTreeMap<u32, String>,
}

impl Default for OrderValues {
    fn default() -> Self {
        Self {
            symbol: String::new(),
            side: "1".into(),
            order_type: "2".into(),
            quantity: String::new(),
            price: String::new(),
            stop_price: String::new(),
            time_in_force: String::new(),
            expire_date: String::new(),
            customer: String::new(),
            optional: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Order {
    pub kind: OrderKind,
    pub values: OrderValues,
    pub original: String,
    carried: Vec<(u32, String)>,
}

impl Order {
    pub fn new(kind: OrderKind, values: OrderValues, original: String) -> Self {
        Self {
            kind,
            values,
            original,
            carried: Vec::new(),
        }
    }

    pub fn from_sent(kind: OrderKind, version: Version, message: Message<'_>) -> Result<Self> {
        let fields = message.fields();
        let value = |tag| {
            fields
                .get(tag)
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .unwrap_or_default()
                .to_owned()
        };
        let order_type = match value(40).as_str() {
            "1" | "2" | "3" | "4" => value(40),
            _ => "2".into(),
        };
        let customer = extract_customer(version, message);
        let mut order = Self::new(
            kind,
            OrderValues {
                symbol: value(55),
                side: value(54),
                order_type,
                quantity: value(38),
                price: value(44),
                stop_price: value(99),
                time_in_force: value(59),
                expire_date: value(432),
                customer,
                optional: BTreeMap::new(),
            },
            value(11),
        );
        order.carried = selected_fields(version, kind, message)?;
        Ok(order)
    }

    pub fn carried(&self) -> &[(u32, String)] {
        &self.carried
    }

    pub fn validate(&self) -> Result<()> {
        let values = &self.values;
        if !wire_text(&values.symbol, 64) || !matches!(values.side.as_str(), "1" | "2") {
            return Err(invalid("Enter a symbol and select Buy or Sell."));
        }
        if self.kind != OrderKind::New && !wire_text(&self.original, 128) {
            return Err(invalid("Enter the original ClOrdID."));
        }
        if !positive_decimal(&values.quantity) {
            return Err(invalid("Enter a positive decimal order quantity."));
        }
        if self.kind != OrderKind::Cancel {
            validate_order_pricing(values)?;
        }
        if !values.customer.is_empty()
            && (values.customer.trim().is_empty() || !wire_text(&values.customer, 64))
        {
            return Err(invalid(
                "Enter a customer ID in printable ASCII (up to 64 characters).",
            ));
        }
        for (&tag, val) in &values.optional {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !wire_text(trimmed, TEXT_MAX) {
                return Err(invalid(format!(
                    "Enter printable ASCII for optional tag {tag}."
                )));
            }
        }
        Ok(())
    }

    pub fn wire_preview(&self, version: Version, additional: &str) -> String {
        let mut parts = vec![
            format!("8={}", version.begin_string()),
            format!("35={}", self.kind.msg_type()),
            "11=<auto>".into(),
        ];
        if self.kind != OrderKind::New && !self.original.is_empty() {
            parts.push(format!("41={}", self.original));
        }
        let values = &self.values;
        if !values.symbol.is_empty() {
            parts.push(format!("55={}", values.symbol));
        }
        parts.push(format!("54={}", values.side));
        if self.kind != OrderKind::Cancel {
            parts.push(format!("40={}", effective_order_type(values)));
            if matches!(effective_order_type(values), "2" | "4") && !values.price.is_empty() {
                parts.push(format!("44={}", values.price));
            }
            if matches!(effective_order_type(values), "3" | "4") && !values.stop_price.is_empty() {
                parts.push(format!("99={}", values.stop_price));
            }
            if !values.time_in_force.is_empty() {
                parts.push(format!("59={}", values.time_in_force));
                if values.time_in_force == "6" && !values.expire_date.is_empty() {
                    parts.push(format!("432={}", values.expire_date));
                }
            }
        }
        if !values.quantity.is_empty() {
            parts.push(format!("38={}", values.quantity));
        }
        for (tag, val) in &values.optional {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                parts.push(format!("{tag}={trimmed}"));
            }
        }
        let extra = additional.trim();
        if !extra.is_empty() {
            for pair in extra.strip_suffix(';').unwrap_or(extra).split(';') {
                let pair = pair.trim();
                if !pair.is_empty() {
                    parts.push(pair.to_owned());
                }
            }
        }
        if self.kind == OrderKind::New && !values.customer.trim().is_empty() {
            let customer = values.customer.trim();
            if version == Version::Fix42 {
                parts.push(format!("109={customer}"));
            } else {
                parts.push(format!("453=1|448={customer}|447=D|452=3"));
            }
        }
        parts.join(" | ")
    }

    pub(crate) fn application(
        &self,
        version: Version,
        id: String,
        time: UtcMillis,
    ) -> Result<Application> {
        let values = &self.values;
        let mut timestamp = [0; 21];
        let time = String::from_utf8_lossy(write_utc_timestamp(time, &mut timestamp)).into_owned();
        let mut fields = vec![(11, id)];
        if self.kind != OrderKind::New {
            fields.push((41, self.original.clone()));
        }
        if self.kind != OrderKind::Cancel {
            append_order_pricing(version, values, &self.carried, &mut fields);
        }
        fields.extend([
            (55, values.symbol.clone()),
            (54, values.side.clone()),
            (60, time),
            (38, values.quantity.clone()),
        ]);
        if self.kind == OrderKind::New {
            append_optional_and_customer(version, values, &mut fields);
        }
        fields.extend_from_slice(&self.carried);
        Application::new(version, self.kind.msg_type(), fields)
    }
}

impl OrderKind {
    fn msg_type(self) -> &'static str {
        match self {
            Self::New => "D",
            Self::Replace => "G",
            Self::Cancel => "F",
        }
    }
}

fn selected_fields(
    version: Version,
    kind: OrderKind,
    message: Message<'_>,
) -> Result<Vec<(u32, String)>> {
    let dict = version.dictionary();
    let source_kind = std::str::from_utf8(message.msg_type()).unwrap_or_default();
    let source = dict
        .message(source_kind)
        .ok_or_else(|| invalid("Unknown source order type."))?;
    let target = dict
        .message(kind.msg_type())
        .ok_or_else(|| invalid("Unknown order type."))?;
    let mut fields = message.fields();
    let mut selected = Vec::new();
    while let Some((number, raw)) = fields.iter().next() {
        if let Some(definition) = source
            .body
            .group(number)
            .or_else(|| target.body.group(number))
        {
            let length = group_length(fields, definition).ok_or_else(|| {
                invalid(format!("The selected order has invalid group {number}."))
            })?;
            if let Some(destination) = target.body.group(number)
                && group_length(fields, destination) == Some(length)
                && !selected.iter().any(|(tag, _)| *tag == number)
            {
                selected.extend(
                    fields
                        .iter()
                        .take(length)
                        .map(|(tag, raw)| retained(dict, tag, raw))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| {
                            invalid(format!("Cannot carry group {number} into the new message."))
                        })?,
                );
            }
            fields = fields.skip(length);
            continue;
        }
        if target.body.contains(number)
            && !matches!(
                number,
                11 | 38 | 40 | 41 | 44 | 54 | 55 | 59 | 60 | 99 | 432
            )
            && !selected.iter().any(|(tag, _)| *tag == number)
            && let Some(field) = retained(dict, number, raw)
        {
            selected.push(field);
        }
        fields = fields.skip(1);
    }
    Ok(selected)
}

fn group_length(fields: Fields<'_>, def: &fix_codec::GroupDef<'_>) -> Option<usize> {
    fields
        .group(def)
        .ok()
        .flatten()
        .map(|group| group.entries().map(|entry| entry.len()).sum::<usize>() + 1)
}

fn retained(dict: &Dictionary, number: u32, raw: &[u8]) -> Option<(u32, String)> {
    let value = std::str::from_utf8(raw).ok()?;
    let field = dict.field(number)?;
    (!reserved(dict, number)
        && wire_text(value, TEXT_MAX)
        && matches_type(field.ty, raw)
        && field.accepts_value(value))
    .then(|| (number, value.to_owned()))
}

fn effective_order_type(values: &OrderValues) -> &str {
    match values.order_type.as_str() {
        "1" | "2" | "3" | "4" => values.order_type.as_str(),
        _ => "2",
    }
}

fn validate_order_pricing(values: &OrderValues) -> Result<()> {
    let ord_type = effective_order_type(values);
    if matches!(ord_type, "2" | "4") && !positive_decimal(&values.price) {
        return Err(invalid("Enter a positive decimal limit price."));
    }
    if matches!(ord_type, "3" | "4") && !positive_decimal(&values.stop_price) {
        return Err(invalid("Enter a positive decimal stop price."));
    }
    if !values.time_in_force.is_empty()
        && !matches!(values.time_in_force.as_str(), "0" | "1" | "3" | "4" | "6")
    {
        return Err(invalid("Select a supported TimeInForce value."));
    }
    if values.time_in_force == "6"
        && !matches_type(FieldType::LocalMktDate, values.expire_date.as_bytes())
    {
        return Err(invalid("Enter GTD ExpireDate (432) as YYYYMMDD."));
    }
    Ok(())
}

fn append_order_pricing(
    version: Version,
    values: &OrderValues,
    carried: &[(u32, String)],
    fields: &mut Vec<(u32, String)>,
) {
    let has_handl = carried.iter().any(|(tag, _)| *tag == 21)
        || values
            .optional
            .get(&21)
            .is_some_and(|v| !v.trim().is_empty());
    if version != Version::Fix44 && !has_handl {
        fields.push((21, "1".into()));
    }
    let ord_type = effective_order_type(values);
    fields.push((40, ord_type.into()));
    if matches!(ord_type, "2" | "4") {
        fields.push((44, values.price.clone()));
    }
    if matches!(ord_type, "3" | "4") {
        fields.push((99, values.stop_price.clone()));
    }
    if !values.time_in_force.is_empty() {
        fields.push((59, values.time_in_force.clone()));
        if values.time_in_force == "6" && !values.expire_date.is_empty() {
            fields.push((432, values.expire_date.clone()));
        }
    }
}

fn append_optional_and_customer(
    version: Version,
    values: &OrderValues,
    fields: &mut Vec<(u32, String)>,
) {
    for (&tag, val) in &values.optional {
        let trimmed = val.trim();
        if !trimmed.is_empty() && !fields.iter().any(|(existing, _)| *existing == tag) {
            fields.push((tag, trimmed.to_owned()));
        }
    }
    if !values.customer.is_empty() {
        let customer = values.customer.trim().to_owned();
        if version == Version::Fix42 {
            fields.push((109, customer));
        } else {
            fields.extend([
                (453, "1".into()),
                (448, customer),
                (447, "D".into()),
                (452, "3".into()),
            ]);
        }
    }
}

pub(crate) fn extract_customer(version: Version, message: Message<'_>) -> String {
    let fields = message.fields();
    if version == Version::Fix42 {
        return fields
            .get(109)
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .unwrap_or_default()
            .to_owned();
    }
    let Some(kind) = std::str::from_utf8(message.msg_type()).ok() else {
        return String::new();
    };
    let Some(def) = version
        .dictionary()
        .message(kind)
        .and_then(|msg| msg.body.group(453))
    else {
        return String::new();
    };
    let Ok(Some(group)) = fields.group(def) else {
        return String::new();
    };
    group
        .entries()
        .find_map(|entry| {
            let mut party_id = None;
            let mut role = None;
            for (tag, raw) in entry.iter() {
                match tag {
                    448 => party_id = std::str::from_utf8(raw).ok(),
                    452 => role = Some(raw),
                    _ => {}
                }
            }
            (role == Some(b"3")).then_some(party_id).flatten()
        })
        .unwrap_or_default()
        .to_owned()
}

fn positive_decimal(text: &str) -> bool {
    let mut parts = text.split('.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    text.len() <= 24
        && digits(whole)
        && fraction.is_none_or(digits)
        && parts.next().is_none()
        && text.bytes().any(|b| (b'1'..=b'9').contains(&b))
}
