use std::collections::BTreeMap;

use super::OrderValues;
use super::execution::automation::{Response, Rule, Settings};
use crate::{Result, invalid};

/// Frequent optional FIX tags that the user can toggle on or off in the New Order dialog.
pub const OPTIONAL_ORDER_FIELDS: &[(u32, &str, &str)] = &[
    (1, "Account", "Account ID"),
    (110, "MinQty", "Minimum fill qty"),
    (167, "SecurityType", "CS, FUT, OPT"),
    (200, "Maturity", "YYYYMM"),
    (15, "Currency", "USD, EUR, GBP"),
    (100, "ExDestination", "Venue MIC / code"),
    (21, "HandlInst", "1=Auto, 2=Broker, 3=Manual"),
    (58, "Text", "Order note"),
];

pub fn default_visible_optional_tags() -> Vec<u32> {
    vec![1]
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
pub enum InspectorDock {
    #[default]
    Right,
    Bottom,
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
    MatteEmerald,
    MatrixNeon,
    BloombergCarbon,
    TokyoMidnight,
    CrimsonTape,
}

impl ThemeId {
    pub const ALL: [Self; 5] = [
        Self::MatteEmerald,
        Self::MatrixNeon,
        Self::BloombergCarbon,
        Self::TokyoMidnight,
        Self::CrimsonTape,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::MatteEmerald => "matte_emerald",
            Self::MatrixNeon => "matrix_neon",
            Self::BloombergCarbon => "bloomberg_carbon",
            Self::TokyoMidnight => "tokyo_midnight",
            Self::CrimsonTape => "crimson_tape",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MatteEmerald => "Matte Emerald",
            Self::MatrixNeon => "Matrix Neon",
            Self::BloombergCarbon => "Bloomberg Carbon",
            Self::TokyoMidnight => "Tokyo Midnight",
            Self::CrimsonTape => "Crimson Tape",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key.trim() {
            "matrix_neon" => Self::MatrixNeon,
            "bloomberg_carbon" => Self::BloombergCarbon,
            "tokyo_midnight" => Self::TokyoMidnight,
            "crimson_tape" => Self::CrimsonTape,
            _ => Self::MatteEmerald,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceLayout {
    pub id: Option<i64>,
    pub name: String,
    pub theme: ThemeId,
    pub inspector_dock: InspectorDock,
    pub left_width: f32,
    pub right_width: f32,
    pub bottom_height: f32,
    pub show_blotter: bool,
    pub left_tab: LeftTab,
    pub hide_heartbeats: bool,
    pub visible_optional_tags: Vec<u32>,
}

impl Default for WorkspaceLayout {
    fn default() -> Self {
        Self {
            id: None,
            name: "3-Col QA Default".into(),
            theme: ThemeId::default(),
            inspector_dock: InspectorDock::Right,
            left_width: 224.0,
            right_width: 350.0,
            bottom_height: 235.0,
            show_blotter: true,
            left_tab: LeftTab::Sessions,
            hide_heartbeats: false,
            visible_optional_tags: default_visible_optional_tags(),
        }
    }
}

pub fn builtin_layouts() -> Vec<WorkspaceLayout> {
    vec![
        WorkspaceLayout::default(),
        WorkspaceLayout {
            name: "2-Col + Bottom Inspector".into(),
            inspector_dock: InspectorDock::Bottom,
            show_blotter: true,
            ..WorkspaceLayout::default()
        },
        WorkspaceLayout {
            name: "Compact Timeline Focus".into(),
            inspector_dock: InspectorDock::Right,
            left_width: 185.0,
            right_width: 320.0,
            show_blotter: false,
            hide_heartbeats: true,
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
    let dock = match layout.inspector_dock {
        InspectorDock::Right => "right",
        InspectorDock::Bottom => "bottom",
    };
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
        "dock={dock}\nleft={:.1}\nright={:.1}\nbottom={:.1}\nblotter={}\ntab={tab}\nhide_hb={}\ntags={tags}\ntheme={}",
        layout.left_width,
        layout.right_width,
        layout.bottom_height,
        u8::from(layout.show_blotter),
        u8::from(layout.hide_heartbeats),
        layout.theme.key(),
    )
}

pub fn decode_layout(id: Option<i64>, name: String, raw: &str) -> WorkspaceLayout {
    let mut layout = WorkspaceLayout {
        id,
        name,
        ..WorkspaceLayout::default()
    };
    for line in raw.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "dock" => {
                layout.inspector_dock = if value == "bottom" {
                    InspectorDock::Bottom
                } else {
                    InspectorDock::Right
                };
            }
            "left" => {
                if let Ok(width) = value.parse::<f32>() {
                    layout.left_width = width.clamp(150.0, 340.0);
                }
            }
            "right" => {
                if let Ok(width) = value.parse::<f32>() {
                    layout.right_width = width.clamp(240.0, 560.0);
                }
            }
            "bottom" => {
                if let Ok(height) = value.parse::<f32>() {
                    layout.bottom_height = height.clamp(140.0, 480.0);
                }
            }
            "blotter" => layout.show_blotter = value != "0",
            "tab" => {
                layout.left_tab = if value == "templates" {
                    LeftTab::Templates
                } else {
                    LeftTab::Sessions
                };
            }
            "hide_hb" => layout.hide_heartbeats = value == "1",
            "tags" => {
                layout.visible_optional_tags = value
                    .split(',')
                    .filter_map(|item| item.trim().parse::<u32>().ok())
                    .collect();
            }
            "theme" => layout.theme = ThemeId::from_key(value),
            _ => {}
        }
    }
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
