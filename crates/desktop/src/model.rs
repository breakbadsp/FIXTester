mod additional;
pub mod blotter;
pub mod bulk;
pub mod dock;
pub mod execution;
pub mod grouped;
pub mod inspect;
pub mod multileg;
pub mod raw;
pub mod templates;

pub use additional::ADDITIONAL_TAGS_ERROR_PREFIX;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use fix_codec::{Fields, GroupDef, Member, Message, UtcMillis, tag, write_utc_timestamp};
use fix_dict::{
    Version,
    schema::{FieldType, MessageDef},
    value::matches_type,
};
use fix_session::Role;

use crate::dialect::{Dialect, SessionDictionary};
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
    /// The dictionary that replaces the standard one of `version`.
    pub dictionary: Option<SessionDictionary>,
}

impl Profile {
    /// The FIX version and the name of the loaded dictionary.
    pub fn protocol(&self) -> String {
        let version = self.version.begin_string();
        self.dictionary.as_ref().map_or_else(
            || version.to_owned(),
            |dictionary| format!("{version} ({})", dictionary.name()),
        )
    }

    pub fn dialect(&self) -> Dialect {
        self.dictionary
            .as_ref()
            .map_or_else(|| self.version.into(), SessionDictionary::dialect)
    }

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
        if self.dialect().version() != self.version {
            return Err(invalid("The dictionary is for another FIX version."));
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

/// An [`Application`] takes this value.
pub(crate) fn sendable(value: &str) -> bool {
    wire_text(value, TEXT_MAX)
}

fn wire_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| (32..=126).contains(&b))
}

#[derive(Debug, Clone)]
pub struct Application {
    pub(crate) version: Version,
    pub(crate) kind: String,
    pub(crate) fields: Vec<(u32, String)>,
}

impl Application {
    pub fn tags(dialect: impl Into<Dialect>, kind: &str, text: &str) -> Result<Self> {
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
        Self::new(dialect, kind, fields)
    }

    pub(crate) fn new(
        dialect: impl Into<Dialect>,
        kind: &str,
        mut fields: Vec<(u32, String)>,
    ) -> Result<Self> {
        let dialect = dialect.into();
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
            if reserved(dialect, *number) || header_group(dialect, kind, *number) {
                return Err(invalid(format!(
                    "Tag {number} is reserved or requires a length/data pair."
                )));
            }
            if !sendable(value) {
                return Err(invalid(format!(
                    "Enter 1 to {TEXT_MAX} printable ASCII characters for tag {number}."
                )));
            }
        }
        header_first(dialect, kind, &mut fields, |(number, _)| *number);
        Ok(Self {
            version: dialect.version(),
            kind: kind.to_owned(),
            fields,
        })
    }
}

impl Application {
    /// As [`Self::new`], but the fields can start with PossResend (97). It belongs to the header,
    /// and the session writes these fields directly after its own header fields.
    pub(crate) fn scripted(
        version: Version,
        kind: &str,
        mut fields: Vec<(u32, String)>,
    ) -> Result<Self> {
        let flag = fields
            .first()
            .is_some_and(|(number, value)| *number == tag::POSS_RESEND && value == "Y")
            .then(|| fields.remove(0));
        let mut message = Self::new(version, kind, fields)?;
        message.fields.splice(0..0, flag);
        Ok(message)
    }
}

/// The header and trailer fields that the session layer writes.
const SESSION_ENVELOPE_TAGS: &[u32] = &[8, 9, 34, 49, 52, 56, 10, 43, 97, 122, 369];

/// Whether the user cannot set `number`. A venue dictionary can require other header fields than
/// the standard one, so its header fields are free unless the session writes them.
fn reserved(dialect: Dialect, number: u32) -> bool {
    let dict = dialect.dictionary();
    let header = if dialect.is_custom() {
        number == tag::MSG_TYPE || SESSION_ENVELOPE_TAGS.contains(&number)
    } else {
        dict.header.contains(number)
    };
    number == 0
        || header
        || dict.trailer.contains(number)
        || dialect
            .data_fields()
            .iter()
            .any(|&(length, data)| number == length || number == data)
}

/// Whether `number` belongs to a group of the header and not to the body of this message. The
/// session cannot write a group in the header.
fn header_group(dialect: Dialect, kind: &str, number: u32) -> bool {
    let dict = dialect.dictionary();
    dialect.is_custom()
        && dict
            .header
            .groups
            .iter()
            .any(|group| in_group(group, number))
        && dict.message(kind).is_none_or(|def| !in_body(def, number))
}

fn in_body(message: &MessageDef, number: u32) -> bool {
    message.body.contains(number)
        || message
            .body
            .groups
            .iter()
            .any(|group| in_group(group, number))
}

/// Whether `number` is the count or a member of `group`, at any depth.
fn in_group(group: &GroupDef<'_>, number: u32) -> bool {
    group.count_tag == number
        || group.members.iter().any(|member| match member {
            Member::Field(tag) => *tag == number,
            Member::Group(nested) => in_group(nested, number),
        })
}

/// Moves the header fields of the venue to the front, because the session writes these fields
/// directly after its own header fields.
fn header_first<T>(dialect: Dialect, kind: &str, fields: &mut [T], number: impl Fn(&T) -> u32) {
    if !dialect.is_custom() {
        return;
    }
    let dict = dialect.dictionary();
    let message = dict.message(kind);
    fields.sort_by_key(|field| {
        let number = number(field);
        let header =
            dict.header.contains(number) && message.is_none_or(|def| !in_body(def, number));
        !header
    });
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
            "1" | "2" | "3" | "4" | "P" => value(40),
            _ => "2".into(),
        };
        let customer = extract_customer(version, message);
        let mut carried = selected_fields(version, kind, message)?;
        let mut optional = BTreeMap::new();
        if kind == OrderKind::Replace {
            carried.retain(|(tag, val)| {
                if templates::is_editable_order_tag(*tag) {
                    optional.entry(*tag).or_insert_with(|| val.clone());
                    false
                } else {
                    true
                }
            });
        }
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
                optional,
            },
            value(11),
        );
        order.carried = carried;
        Ok(order)
    }

    pub fn carried(&self) -> &[(u32, String)] {
        &self.carried
    }

    pub fn validate(&self) -> Result<()> {
        let values = &self.values;
        if !wire_text(&values.symbol, 64) || !matches!(values.side.as_str(), "1" | "2" | "5" | "6")
        {
            return Err(invalid("Enter a symbol and select a supported Side."));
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
        let mut parts = vec![format!("8={}", version.begin_string())];
        self.append_body_parts(version, additional, "<auto>", &mut parts);
        parts.join(" | ")
    }

    /// Formats the current order draft (even if incomplete or invalid) as pipe-delimited raw FIX
    /// for one-click handoff to the Raw FIX editor.
    pub fn to_raw_fix(&self, version: Version, additional: &str) -> String {
        let mut parts = Vec::new();
        self.append_body_parts(version, additional, "{{CLORD_ID}}", &mut parts);
        parts.join("|")
    }

    fn append_body_parts(
        &self,
        version: Version,
        additional: &str,
        cl_ord_id: &str,
        parts: &mut Vec<String>,
    ) {
        parts.push(format!("35={}", self.kind.msg_type()));
        parts.push(format!("11={cl_ord_id}"));
        if self.kind != OrderKind::New && !self.original.is_empty() {
            parts.push(format!("41={}", self.original));
        }
        let values = &self.values;
        if !values.symbol.is_empty() {
            parts.push(format!("55={}", values.symbol));
        }
        parts.push(format!("54={}", values.side));
        if self.kind != OrderKind::Cancel {
            let has_handl = self.carried.iter().any(|(tag, _)| *tag == 21)
                || values
                    .optional
                    .get(&21)
                    .is_some_and(|v| !v.trim().is_empty());
            if version != Version::Fix44 && !has_handl {
                parts.push("21=1".into());
            }
            let ord_type = effective_order_type(values);
            parts.push(format!("40={ord_type}"));
            if matches!(ord_type, "2" | "4" | "P") && !values.price.is_empty() {
                parts.push(format!("44={}", values.price));
            }
            if matches!(ord_type, "3" | "4") && !values.stop_price.is_empty() {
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
        self.append_preview_extras(version, additional, parts);
    }

    fn append_preview_extras(&self, version: Version, additional: &str, parts: &mut Vec<String>) {
        let values = &self.values;
        if self.kind != OrderKind::Cancel {
            for (tag, val) in &values.optional {
                let trimmed = val.trim();
                if !trimmed.is_empty() && !self.carried.iter().any(|(existing, _)| existing == tag)
                {
                    parts.push(format!("{tag}={trimmed}"));
                }
            }
        }
        for (tag, val) in &self.carried {
            parts.push(format!("{tag}={val}"));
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
        if self.kind != OrderKind::Cancel {
            order_parties(
                version,
                values.customer.trim(),
                "",
                &self.carried,
                |tag, value| {
                    parts.push(format!("{tag}={value}"));
                },
            );
        }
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
        if self.kind != OrderKind::Cancel {
            append_optional_and_customer(version, values, &self.carried, &mut fields);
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
                        .map(|(tag, raw)| retained(version, tag, raw))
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
            && let Some(field) = retained(version, number, raw)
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

fn retained(version: Version, number: u32, raw: &[u8]) -> Option<(u32, String)> {
    let value = std::str::from_utf8(raw).ok()?;
    let field = version.dictionary().field(number)?;
    (!reserved(version.into(), number)
        && wire_text(value, TEXT_MAX)
        && matches_type(field.ty, raw)
        && field.accepts_value(value))
    .then(|| (number, value.to_owned()))
}

fn effective_order_type(values: &OrderValues) -> &str {
    match values.order_type.as_str() {
        "1" | "2" | "3" | "4" | "P" => values.order_type.as_str(),
        _ => "2",
    }
}

fn validate_order_pricing(values: &OrderValues) -> Result<()> {
    let ord_type = effective_order_type(values);
    if matches!(ord_type, "2" | "4") && !positive_decimal(&values.price) {
        return Err(invalid("Enter a positive decimal limit price."));
    }
    if ord_type == "P" && !values.price.trim().is_empty() && !positive_decimal(&values.price) {
        return Err(invalid(
            "Enter a positive decimal limit cap price or leave blank.",
        ));
    }
    if matches!(ord_type, "3" | "4") && !positive_decimal(&values.stop_price) {
        return Err(invalid("Enter a positive decimal stop price."));
    }
    if !values.time_in_force.is_empty()
        && !matches!(
            values.time_in_force.as_str(),
            "0" | "1" | "2" | "3" | "4" | "6" | "7"
        )
    {
        return Err(invalid("Select a supported TimeInForce value."));
    }
    if values.time_in_force == "6" {
        let valid_date = matches_type(FieldType::LocalMktDate, values.expire_date.as_bytes());
        let valid_time = values
            .optional
            .get(&126)
            .is_some_and(|val| matches_type(FieldType::UtcTimestamp, val.trim().as_bytes()));
        if !valid_date && !valid_time {
            return Err(invalid(
                "Enter GTD ExpireDate (432) as YYYYMMDD or ExpireTime (126) as YYYYMMDD-HH:MM:SS.",
            ));
        }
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
    if matches!(ord_type, "2" | "4") || (ord_type == "P" && !values.price.trim().is_empty()) {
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
    carried: &[(u32, String)],
    fields: &mut Vec<(u32, String)>,
) {
    for (&tag, val) in &values.optional {
        let trimmed = val.trim();
        if !trimmed.is_empty()
            && !fields.iter().any(|(existing, _)| *existing == tag)
            && !carried.iter().any(|(existing, _)| *existing == tag)
        {
            fields.push((tag, trimmed.to_owned()));
        }
    }
    order_parties(
        version,
        values.customer.trim(),
        "",
        carried,
        |tag, value| {
            fields.push((tag, value.to_owned()));
        },
    );
}

/// An explicit identity on this message takes precedence over the profile's defaults.
pub(crate) fn order_parties(
    version: Version,
    customer: &str,
    trader: &str,
    extra: &[(u32, String)],
    mut emit: impl FnMut(u32, &str),
) {
    if (customer.is_empty() && trader.is_empty()) || extra.iter().any(|(tag, _)| *tag == 453) {
        return;
    }
    let client = !customer.is_empty() && !extra.iter().any(|(tag, _)| *tag == 109);
    if version == Version::Fix42 {
        if client {
            emit(109, customer);
        }
        return;
    }
    if client || !trader.is_empty() {
        emit(
            453,
            if client && !trader.is_empty() {
                "2"
            } else {
                "1"
            },
        );
        for (used, id, role) in [(client, customer, "3"), (!trader.is_empty(), trader, "11")] {
            if used {
                emit(448, id);
                emit(447, "D");
                emit(452, role);
            }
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

/// The whole and fraction digits of an unsigned decimal. One part may be empty, so ".5" and
/// "5." are numbers; ".", "1e1", and "1,5" are not. Desktop and web read numbers with it.
pub(crate) fn decimal_parts(text: &str) -> Option<(&str, &str)> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty()))
        .then_some((whole, fraction))
}

fn positive_decimal(text: &str) -> bool {
    text.len() <= 24
        && decimal_parts(text).is_some()
        && text.bytes().any(|b| (b'1'..=b'9').contains(&b))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;

    use fix_codec::{Decoder, Encoder};
    use fix_dict::{Version, value::matches_type};

    use super::templates::{
        COMMON_ORDER_TAG_SPECS, HANDL_INST_OPTIONS, SECURITY_ID_SOURCE_OPTIONS,
        apply_common_order_defaults,
    };
    use super::*;

    /// Ticket numbers read the decimal form of `decimal_parts`: a missing whole or fraction
    /// part is allowed; an exponent, a comma, or a sign is not.
    #[test]
    fn a_script_can_set_poss_resend_as_its_first_field_only() {
        let (flag, side) = ((97, "Y".to_owned()), (54, "1".to_owned()));
        let send =
            |fields: &[(u32, String)]| Application::scripted(Version::Fix44, "D", fields.to_vec());
        let both = [flag.clone(), side.clone()];
        let message = send(&both).unwrap();
        assert_eq!(message.fields, both);
        let plain = [side.clone()];
        assert_eq!(send(&plain).unwrap().fields, plain);
        assert!(send(&[side.clone(), flag.clone()]).is_err());
        assert!(send(&[(97, "N".to_owned()), side.clone()]).is_err());
        assert!(Application::new(Version::Fix44, "D", vec![flag, side]).is_err());
    }

    #[test]
    fn number_fields_accept_a_missing_whole_or_fraction_and_reject_exponents_and_commas() {
        for ok in ["5", "0.5", ".5", "5.", "10.25", "007"] {
            assert!(positive_decimal(ok), "{ok:?} is rejected");
        }
        for bad in ["", ".", "1e1", "1,5", "-1", "+1", "1.2.3", "1 5", "0x1"] {
            assert!(!positive_decimal(bad), "{bad:?} is accepted");
        }
        for zero in ["0", "0.0", ".0", "0."] {
            assert!(!positive_decimal(zero), "{zero:?} is accepted");
        }
    }

    #[test]
    fn common_order_tags_and_presets_match_all_fix_dictionaries() {
        for version in Version::ALL {
            let dict = version.dictionary();
            let new_msg = dict.message("D").unwrap();
            let rpl_msg = dict.message("G").unwrap();

            for &(code, _, _) in HANDL_INST_OPTIONS {
                if code.is_empty() {
                    continue;
                }
                let field = dict.field(21).unwrap();
                assert!(new_msg.body.contains(21) && rpl_msg.body.contains(21));
                assert!(matches_type(field.ty, code.as_bytes()));
                assert!(field.accepts_value(code));
            }
            for &(code, _, _) in SECURITY_ID_SOURCE_OPTIONS {
                if code.is_empty() || (version == Version::Fix42 && code == "A") {
                    continue;
                }
                let field = dict.field(22).unwrap();
                assert!(new_msg.body.contains(22) && rpl_msg.body.contains(22));
                assert!(matches_type(field.ty, code.as_bytes()));
                assert!(field.accepts_value(code));
            }
            assert!(new_msg.body.contains(48) && rpl_msg.body.contains(48));

            for spec in COMMON_ORDER_TAG_SPECS {
                if !spec.supported_in(version) {
                    continue;
                }
                assert!(
                    new_msg.body.contains(spec.tag),
                    "tag {} missing from {version:?} 35=D",
                    spec.tag
                );
                assert!(
                    rpl_msg.body.contains(spec.tag),
                    "tag {} missing from {version:?} 35=G",
                    spec.tag
                );
                let field = dict.field(spec.tag).unwrap();
                if !spec.default_value.is_empty() {
                    assert!(
                        matches_type(field.ty, spec.default_value.as_bytes())
                            && field.accepts_value(spec.default_value),
                        "default {:?} invalid for tag {} in {version:?}",
                        spec.default_value,
                        spec.tag
                    );
                }
                for &(code, _) in spec.presets {
                    // Presets are filtered per-version in the UI via `field.accepts_value`,
                    // so every preset must still match the field wire type and be valid in
                    // at least one supported FIX version.
                    assert!(
                        matches_type(field.ty, code.as_bytes()),
                        "preset {code:?} fails type check for tag {} in {version:?}",
                        spec.tag
                    );
                    let accepted_anywhere = Version::ALL.into_iter().any(|v| {
                        spec.supported_in(v)
                            && v.dictionary()
                                .field(spec.tag)
                                .is_some_and(|f| f.accepts_value(code))
                    });
                    assert!(
                        accepted_anywhere,
                        "preset {code:?} is not accepted in any supported FIX version for tag {}",
                        spec.tag
                    );
                }
            }
        }
    }

    #[test]
    fn apply_common_order_defaults_produces_valid_unique_tags_per_version() {
        for version in Version::ALL {
            let mut values = OrderValues {
                side: "5".into(),
                ..OrderValues::default()
            };
            apply_common_order_defaults(version, &mut values);
            let order = Order::new(OrderKind::New, values, String::new());
            order.validate().unwrap();
            let app = order
                .application(version, "CL-1".into(), UtcMillis(1_700_000_000_000))
                .unwrap();

            let mut seen = BTreeSet::new();
            for (tag, _) in &app.fields {
                assert!(seen.insert(*tag), "duplicate tag {tag} in {version:?}");
            }
            assert!(seen.contains(&21));
            assert!(seen.contains(&22));
            assert!(seen.contains(&48));
            assert!(seen.contains(&114));
            if version == Version::Fix42 {
                assert!(seen.contains(&47));
                assert!(!seen.contains(&528));
            } else {
                assert!(seen.contains(&528));
                assert!(!seen.contains(&47));
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn replace_from_sent_extracts_editable_tags_without_duplicates_and_cancel_stays_valid() {
        let mut values = OrderValues {
            symbol: "AAPL".into(),
            side: "1".into(),
            order_type: "2".into(),
            quantity: "100".into(),
            price: "190.50".into(),
            time_in_force: "0".into(),
            customer: "CUST-1".into(),
            ..OrderValues::default()
        };
        for (tag, val) in [
            (21, "1"),
            (22, "4"),
            (48, "US0378331005"),
            (1, "ACC-9"),
            (18, "6"),
            (110, "10"),
            (111, "50"),
            (15, "USD"),
            (100, "XNAS"),
            (167, "CS"),
            (207, "XNAS"),
            (528, "A"),
            (77, "O"),
            (63, "0"),
            (847, "1"),
            (58, "Initial"),
        ] {
            values.optional.insert(tag, val.into());
        }
        let original = Order::new(OrderKind::New, values, String::new());
        let app = original
            .application(
                Version::Fix44,
                "CL-ORIG".into(),
                UtcMillis(1_700_000_000_000),
            )
            .unwrap();
        let mut encoder = Encoder::new(MESSAGE_MAX);
        let mut body = encoder.start(b"D");
        body.field(49, b"BUY");
        body.field(56, b"SELL");
        body.field(34, b"2");
        body.field(52, b"20261214-10:00:00.000");
        for (tag, val) in &app.fields {
            body.field(*tag, val.as_bytes());
        }
        let wire = body.finish(b"FIX.4.4").unwrap().to_vec();

        let mut decoder = Decoder::new(FIELDS_MAX);
        let msg = decoder.decode(&wire).unwrap();

        let mut replace = Order::from_sent(OrderKind::Replace, Version::Fix44, msg).unwrap();
        assert_eq!(
            replace.values.optional.get(&21).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            replace.values.optional.get(&22).map(String::as_str),
            Some("4")
        );
        assert_eq!(
            replace.values.optional.get(&48).map(String::as_str),
            Some("US0378331005")
        );
        assert_eq!(
            replace.values.optional.get(&18).map(String::as_str),
            Some("6")
        );
        assert_eq!(
            replace.values.optional.get(&528).map(String::as_str),
            Some("A")
        );
        assert!(
            !replace
                .carried()
                .iter()
                .any(|(t, _)| *t == 22 || *t == 48 || *t == 21)
        );
        assert!(replace.carried().iter().any(|(t, _)| *t == 453));

        replace.values.optional.insert(21, "3".into());
        replace.values.optional.insert(110, "25".into());
        replace.values.optional.remove(&58);
        replace.values.price = "192.00".into();
        replace.validate().unwrap();

        let rpl_app = replace
            .application(
                Version::Fix44,
                "CL-RPL".into(),
                UtcMillis(1_700_000_001_000),
            )
            .unwrap();
        let mut seen = BTreeSet::new();
        for (tag, _) in &rpl_app.fields {
            assert!(seen.insert(*tag), "duplicate tag {tag} on Replace");
        }
        let find = |t: u32| {
            rpl_app
                .fields
                .iter()
                .find(|(tag, _)| *tag == t)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find(21), Some("3"));
        assert_eq!(find(22), Some("4"));
        assert_eq!(find(48), Some("US0378331005"));
        assert_eq!(find(110), Some("25"));
        assert_eq!(find(111), Some("50"));
        assert_eq!(find(44), Some("192.00"));
        assert_eq!(find(448), Some("CUST-1"));
        assert_eq!(find(58), None);

        let cancel = Order::from_sent(OrderKind::Cancel, Version::Fix44, msg).unwrap();
        cancel.validate().unwrap();
        let cxl_app = cancel
            .application(
                Version::Fix44,
                "CL-CXL".into(),
                UtcMillis(1_700_000_002_000),
            )
            .unwrap();
        assert!(cxl_app.fields.iter().any(|(t, v)| *t == 22 && v == "4"));
        assert!(
            cxl_app
                .fields
                .iter()
                .any(|(t, v)| *t == 48 && v == "US0378331005")
        );
        assert!(
            !cxl_app
                .fields
                .iter()
                .any(|(t, _)| matches!(*t, 18 | 21 | 110 | 111))
        );
    }

    #[test]
    fn pegged_short_and_gtd_expire_time_validate_and_encode() {
        let mut values = OrderValues {
            symbol: "MSFT".into(),
            side: "5".into(),
            order_type: "P".into(),
            quantity: "50".into(),
            price: String::new(),
            time_in_force: "6".into(),
            expire_date: String::new(),
            ..OrderValues::default()
        };
        values.optional.insert(211, "-0.01".into());
        values.optional.insert(126, "20261214-16:00:00".into());
        values.optional.insert(114, "N".into());
        let order = Order::new(OrderKind::New, values, String::new());
        order.validate().unwrap();
        let app = order
            .application(
                Version::Fix44,
                "CL-PEG".into(),
                UtcMillis(1_700_000_000_000),
            )
            .unwrap();
        assert!(app.fields.iter().any(|(t, v)| *t == 40 && v == "P"));
        assert!(!app.fields.iter().any(|(t, _)| *t == 44));
        assert!(app.fields.iter().any(|(t, v)| *t == 211 && v == "-0.01"));
        assert!(
            app.fields
                .iter()
                .any(|(t, v)| *t == 126 && v == "20261214-16:00:00")
        );
    }
}
