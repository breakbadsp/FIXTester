//! Column catalogs and saved layouts for the order blotter and FIX timeline.

use std::collections::{BTreeMap, BTreeSet};

use fix_codec::{tag::msg_type, write_utc_timestamp};

use super::inspect::{BlotterOrder, enum_label};
use crate::dialect::Dialect;
use crate::store::{Entry, escape};

pub trait Column: Copy + Ord + std::hash::Hash + 'static {
    const ALL: &'static [Self];
    fn key(self) -> &'static str;
    fn label(self) -> &'static str;
    fn default_visible(self) -> bool;
    fn numeric(self) -> bool;
}

macro_rules! columns {
    ($name:ident, $($variant:ident = ($key:literal, $label:literal, $default:literal, $numeric:literal)),+ $(,)?) => {
        /// One blotter column. Declaration order is the default display order.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($variant,)+
        }

        impl Column for $name {
            const ALL: &[Self] = &[$(Self::$variant,)+];

            /// Stable key for saved layouts and the web page.
            fn key(self) -> &'static str {
                match self { $(Self::$variant => $key,)+ }
            }

            fn label(self) -> &'static str {
                match self { $(Self::$variant => $label,)+ }
            }

            fn default_visible(self) -> bool {
                match self { $(Self::$variant => $default,)+ }
            }

            /// Numeric columns are right-aligned.
            fn numeric(self) -> bool {
                match self { $(Self::$variant => $numeric,)+ }
            }
        }
    };
}

columns! { BlotterColumn,
    Time = ("time", "Time", true, false),
    ClOrdId = ("cl_ord_id", "ClOrdID", true, false),
    Symbol = ("symbol", "Symbol", true, false),
    Side = ("side", "Side", true, false),
    Qty = ("quantity", "Qty", true, true),
    Price = ("price", "Price", true, true),
    CumQty = ("cum_qty", "CumQty", true, true),
    Leaves = ("leaves_qty", "Leaves", true, true),
    AvgPx = ("avg_px", "AvgPx", true, true),
    Status = ("status", "Status", true, false),
    OrderId = ("order_id", "OrderID", false, false),
    OrigClOrdId = ("orig_cl_ord_id", "OrigClOrdID", false, false),
    Account = ("account", "Account", false, false),
    Customer = ("customer", "Customer", false, false),
    OrdType = ("order_type", "OrdType", false, false),
    Tif = ("tif", "TIF", false, false),
    LastPx = ("last_px", "LastPx", false, true),
    ExecType = ("exec_type", "ExecType", false, false),
    Text = ("text", "Text", false, false),
}

columns! { MessageColumn,
    Time = ("time", "UTC", true, false),
    Direction = ("direction", "Dir", true, false),
    Kind = ("kind", "35", true, false),
    Seq = ("seq", "Seq", true, true),
    Message = ("message", "Message", true, false),
    Badge = ("badge", "Event", true, false),
    Symbol = ("symbol", "Symbol", true, false),
    Side = ("side", "Side", true, false),
    Qty = ("quantity", "Qty", true, true),
    Price = ("price", "Price", true, true),
    ClOrdId = ("cl_ord_id", "ClOrdID", true, false),
    ExecType = ("exec_type", "ExecType", true, false),
    Status = ("status", "Status", true, false),
    Summary = ("summary", "Summary", true, false),
    OrderId = ("order_id", "OrderID", false, false),
    OrigClOrdId = ("orig_cl_ord_id", "OrigClOrdID", false, false),
    ExecId = ("exec_id", "ExecID", false, false),
    OrdType = ("order_type", "OrdType", false, false),
    Tif = ("tif", "TIF", false, false),
    OrdStatus = ("ord_status", "OrdStatus", false, false),
    CumQty = ("cum_qty", "CumQty", false, true),
    Leaves = ("leaves_qty", "Leaves", false, true),
    LastQty = ("last_qty", "LastQty", false, true),
    LastPx = ("last_px", "LastPx", false, true),
    Sender = ("sender", "Sender", false, false),
    Target = ("target", "Target", false, false),
    Text = ("text", "Text", false, false),
}

pub type MessageDetails = BTreeMap<&'static str, String>;

fn message_name(dialect: Dialect, kind: &str) -> &str {
    if kind.is_empty() {
        return "Unframed data";
    }
    dialect.dictionary().message(kind).map_or(kind, |m| m.name)
}

/// Decode each message independently. A report must never inherit fields from a later order.
/// A column stays empty when the dictionary of the session uses its tag for something else.
pub fn message_details(dialect: impl Into<Dialect>, row: &Entry) -> MessageDetails {
    use MessageColumn as M;
    let dialect = dialect.into();
    let mut details = MessageDetails::new();
    let mut buffer = [0; 21];
    let time = std::str::from_utf8(write_utc_timestamp(row.time, &mut buffer)).unwrap_or_default();
    details.insert(M::Time.key(), time.get(9..).unwrap_or(time).to_owned());
    let name = match row.kind.as_str() {
        kind if !dialect.standard_orders() && !msg_type::is_admin(kind.as_bytes()) => {
            message_name(dialect, kind)
        }
        "D" => "New order",
        "G" => "Replace request",
        "F" => "Cancel request",
        "8" => "Execution report",
        "9" => "Cancel reject",
        "AB" => "Multileg order",
        "AC" => "Multileg replace",
        "H" => "Status request",
        "1" => "Test request",
        "2" => "Resend request",
        "4" => "Sequence reset",
        kind => message_name(dialect, kind),
    };
    details.insert(M::Message.key(), name.to_owned());
    let mut decoder = dialect.decoder();
    if let Ok(message) = decoder.decode(&row.raw) {
        let fields = message.fields();
        for (column, tag) in [
            (M::Symbol, 55),
            (M::Side, 54),
            (M::Qty, 38),
            (M::Price, 44),
            (M::ClOrdId, 11),
            (M::ExecType, 150),
            (M::OrderId, 37),
            (M::OrigClOrdId, 41),
            (M::ExecId, 17),
            (M::OrdType, 40),
            (M::Tif, 59),
            (M::OrdStatus, 39),
            (M::CumQty, 14),
            (M::Leaves, 151),
            (M::LastQty, 32),
            (M::LastPx, 31),
            (M::Sender, 49),
            (M::Target, 56),
            (M::Text, 58),
        ] {
            if let Some(raw) = fields.get(tag).filter(|_| dialect.keeps_field(tag)) {
                let value = match tag {
                    54 | 150 | 40 | 59 | 39 => enum_label(dialect, tag, raw),
                    _ => escape(raw),
                };
                details.insert(column.key(), value);
            }
        }
    }
    details
}

impl BlotterColumn {
    /// Plain text of the cell. Side and Status have their own widgets; this gives
    /// their raw value.
    pub fn text(self, order: &BlotterOrder) -> String {
        match self {
            Self::Time => {
                let mut buffer = [0; 21];
                let full = std::str::from_utf8(write_utc_timestamp(order.first_time, &mut buffer))
                    .unwrap_or_default();
                full.get(9..).unwrap_or(full).to_owned()
            }
            Self::ClOrdId => order.latest_cl_ord_id.clone(),
            Self::Symbol => order.symbol.clone(),
            Self::Side => order.side.clone(),
            Self::Qty => order.quantity.clone(),
            Self::Price => order.price.clone(),
            Self::CumQty => order.cum_qty.clone(),
            Self::Leaves => order.leaves_qty.clone(),
            Self::AvgPx => order.avg_px.clone(),
            Self::Status => order.status().0.to_owned(),
            Self::OrderId => order.order_id.clone(),
            Self::OrigClOrdId => order.orig_cl_ord_id.clone(),
            Self::Account => order.account.clone(),
            Self::Customer => order.customer.clone(),
            Self::OrdType => order.order_type.clone(),
            Self::Tif => order.tif.clone(),
            Self::LastPx => order.last_px.clone(),
            Self::ExecType => order.exec_type.clone(),
            Self::Text => order.text.clone(),
        }
    }
}

/// The catalog as a JSON array for the web page.
pub fn catalog_json() -> String {
    columns_json::<BlotterColumn>()
}

pub fn columns_json<C: Column>() -> String {
    let items: Vec<serde_json::Value> = C::ALL
        .iter()
        .map(|column| {
            serde_json::json!({
                "key": column.key(),
                "label": column.label(),
                "default": column.default_visible(),
                "numeric": column.numeric(),
            })
        })
        .collect();
    serde_json::Value::Array(items).to_string()
}

/// The visible columns in display order. At least one column stays visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Columns<C> {
    visible: Vec<C>,
    widths: BTreeMap<C, u16>,
}

pub type ColumnLayout = Columns<BlotterColumn>;
pub type TimelineLayout = Columns<MessageColumn>;

impl<C: Column> Default for Columns<C> {
    fn default() -> Self {
        Self {
            visible: C::ALL
                .iter()
                .copied()
                .filter(|column| column.default_visible())
                .collect(),
            widths: BTreeMap::new(),
        }
    }
}

impl<C: Column> Columns<C> {
    /// Reads a comma-separated key list. Unknown and repeated keys are dropped. A value with
    /// no known key gives the default.
    pub fn parse(text: &str) -> Self {
        let mut layout = Self {
            visible: Vec::new(),
            widths: BTreeMap::new(),
        };
        for item in text.split(',').map(str::trim) {
            let (key, width) = item.split_once(':').unwrap_or((item, ""));
            if let Some(column) = C::ALL.iter().copied().find(|c| c.key() == key)
                && !layout.is_visible(column)
            {
                layout.visible.push(column);
                layout.resize(column, width.parse().ok());
            }
        }
        if layout.visible.is_empty() {
            Self::default()
        } else {
            layout
        }
    }

    pub fn encode(&self) -> String {
        self.visible
            .iter()
            .map(|&column| match self.width(column) {
                Some(width) => format!("{}:{width}", column.key()),
                None => column.key().to_owned(),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn width(&self, column: C) -> Option<u16> {
        self.widths.get(&column).copied()
    }

    pub fn resize(&mut self, column: C, width: Option<u16>) {
        if let Some(width) = width.filter(|&w| w > 0) {
            self.widths.insert(column, width);
        } else {
            self.widths.remove(&column);
        }
    }

    pub fn fit_all(&mut self) {
        self.widths.clear();
    }

    pub fn move_to(&mut self, column: C, to: usize) {
        if let Some(at) = self.visible.iter().position(|&c| c == column)
            && to < self.visible.len()
        {
            self.visible.remove(at);
            self.visible.insert(to, column);
        }
    }

    pub fn visible(&self) -> &[C] {
        &self.visible
    }

    pub fn is_visible(&self, column: C) -> bool {
        self.visible.contains(&column)
    }

    /// Hidden columns in catalog order.
    pub fn hidden(&self) -> Vec<C> {
        C::ALL
            .iter()
            .copied()
            .filter(|column| !self.is_visible(*column))
            .collect()
    }

    pub fn set_visible(&mut self, column: C, visible: bool) {
        if visible && !self.is_visible(column) {
            self.visible.push(column);
        } else if !visible && self.visible.len() > 1 {
            self.widths.remove(&column);
            self.visible.retain(|c| *c != column);
        }
    }

    /// Moves a visible column one place earlier (`up`) or later.
    pub fn shift(&mut self, column: C, up: bool) {
        let Some(at) = self.visible.iter().position(|c| *c == column) else {
            return;
        };
        let to = if up {
            at.checked_sub(1)
        } else {
            Some(at + 1).filter(|to| *to < self.visible.len())
        };
        if let Some(to) = to {
            self.visible.swap(at, to);
        }
    }
}

/// How a row checkbox was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickKind {
    /// Select only this row, or clear it when it is the only selected row.
    Plain,
    /// Select the range from the last clicked row to this row.
    Range,
    /// Toggle this row and keep the others.
    Toggle,
}

/// Selected orders, kept by root ClOrdID so a refresh keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    roots: BTreeSet<String>,
    anchor: Option<String>,
}

impl Selection {
    pub fn roots(&self) -> &BTreeSet<String> {
        &self.roots
    }

    pub fn contains(&self, root: &str) -> bool {
        self.roots.contains(root)
    }

    /// `visible` holds the root ClOrdIDs of the shown rows in display order.
    pub fn click(&mut self, visible: &[&str], root: &str, kind: ClickKind) {
        let anchor_at = self
            .anchor
            .as_deref()
            .and_then(|anchor| visible.iter().position(|r| *r == anchor));
        let at = visible.iter().position(|r| *r == root);
        match (kind, anchor_at, at) {
            (ClickKind::Range, Some(from), Some(to)) => {
                let (low, high) = (from.min(to), from.max(to));
                self.roots = visible[low..=high]
                    .iter()
                    .map(|r| (*r).to_owned())
                    .collect();
                return;
            }
            (ClickKind::Toggle, ..) => {
                if !self.roots.remove(root) {
                    self.roots.insert(root.to_owned());
                }
            }
            _ => {
                let only = self.roots.len() == 1 && self.roots.contains(root);
                self.roots.clear();
                if !only {
                    self.roots.insert(root.to_owned());
                }
            }
        }
        self.anchor = Some(root.to_owned());
    }

    /// Header checkbox: selects every visible row, or clears all when all are selected.
    pub fn toggle_all(&mut self, visible: &[&str]) {
        if Self::all_of(&self.roots, visible) {
            self.roots.clear();
        } else {
            self.roots = visible.iter().map(|r| (*r).to_owned()).collect();
        }
    }

    pub fn all_selected(&self, visible: &[&str]) -> bool {
        Self::all_of(&self.roots, visible)
    }

    fn all_of(roots: &BTreeSet<String>, visible: &[&str]) -> bool {
        !visible.is_empty() && visible.iter().all(|r| roots.contains(*r))
    }

    /// Drops rows that are no longer shown.
    pub fn retain_visible(&mut self, visible: &[&str]) {
        self.roots.retain(|r| visible.contains(&r.as_str()));
        if self
            .anchor
            .as_deref()
            .is_some_and(|anchor| !visible.contains(&anchor))
        {
            self.anchor = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fix_dict::Version;

    #[test]
    fn message_values_keep_fix_codes_and_do_not_carry_forward() {
        use super::super::inspect::tests::entry;
        use crate::store::Direction;
        let order = entry(
            1,
            0,
            Direction::Sent,
            "D",
            &[(55, "XYZ"), (54, "1"), (40, "2"), (44, "10.00")],
        );
        let fields = message_details(Version::Fix44, &order);
        assert_eq!(fields["message"], "New order");
        assert_eq!(fields["side"], "1  Buy");
        assert_eq!(fields["order_type"], "2  Limit");
        assert_eq!(fields["price"], "10.00");
        let report = entry(2, 0, Direction::Received, "8", &[(150, "F"), (39, "1")]);
        let fields = message_details(Version::Fix44, &report);
        assert_eq!(fields["exec_type"], "F  Trade");
        assert!(!fields.contains_key("price"));
    }

    #[test]
    fn catalog_lists_each_column_once_with_the_default_set_in_order() {
        let keys: Vec<_> = BlotterColumn::ALL.iter().map(|c| c.key()).collect();
        let unique: BTreeSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        let default: Vec<_> = ColumnLayout::default()
            .visible()
            .iter()
            .map(|c| c.label())
            .collect();
        assert_eq!(
            default,
            [
                "Time", "ClOrdID", "Symbol", "Side", "Qty", "Price", "CumQty", "Leaves", "AvgPx",
                "Status"
            ]
        );
        let optional: Vec<_> = ColumnLayout::default()
            .hidden()
            .iter()
            .map(|c| c.label())
            .collect();
        assert_eq!(
            optional,
            [
                "OrderID",
                "OrigClOrdID",
                "Account",
                "Customer",
                "OrdType",
                "TIF",
                "LastPx",
                "ExecType",
                "Text"
            ]
        );
        let numeric: Vec<_> = BlotterColumn::ALL
            .iter()
            .filter(|c| c.numeric())
            .map(|c| c.key())
            .collect();
        assert_eq!(
            numeric,
            [
                "quantity",
                "price",
                "cum_qty",
                "leaves_qty",
                "avg_px",
                "last_px"
            ]
        );
        let json: serde_json::Value = serde_json::from_str(&catalog_json()).unwrap();
        assert_eq!(json.as_array().unwrap().len(), BlotterColumn::ALL.len());
        assert_eq!(json[0]["key"], "time");
        assert_eq!(json[4]["numeric"], true);
        assert_eq!(json[10]["default"], false);
    }

    #[test]
    fn layout_key_parse_handles_missing_unknown_and_duplicate_keys() {
        let default = ColumnLayout::default();
        let cases: [(&str, &[&str]); 7] = [
            ("", &[]),
            ("garbage,,nope", &[]),
            ("symbol,price", &["symbol", "price"]),
            ("symbol,old_key,symbol,price", &["symbol", "price"]),
            ("actions,symbol", &["symbol"]),
            (" text , order_id ", &["text", "order_id"]),
            ("actions", &[]),
        ];
        for (text, expected) in cases {
            let layout = ColumnLayout::parse(text);
            let keys: Vec<_> = layout.visible().iter().map(|c| c.key()).collect();
            if expected.is_empty() {
                assert_eq!(layout, default, "{text:?}");
            } else {
                assert_eq!(keys, expected, "{text:?}");
            }
            assert_eq!(ColumnLayout::parse(&layout.encode()), layout);
        }
    }

    #[test]
    fn picker_hides_shows_and_moves_but_keeps_one_column() {
        let mut layout = ColumnLayout::default();
        layout.set_visible(BlotterColumn::Time, false);
        assert!(!layout.is_visible(BlotterColumn::Time));
        layout.set_visible(BlotterColumn::Text, true);
        let keys: Vec<_> = layout.visible().iter().map(|c| c.key()).collect();
        assert_eq!(keys.last(), Some(&"text"));
        layout.shift(BlotterColumn::Text, true);
        layout.shift(BlotterColumn::ClOrdId, true);
        let keys: Vec<_> = layout.visible().iter().map(|c| c.key()).collect();
        assert_eq!(keys[0], "cl_ord_id");
        assert_eq!(keys[keys.len() - 2..], ["text", "status"]);
        let mut single = ColumnLayout::parse("actions,symbol");
        single.set_visible(BlotterColumn::Symbol, false);
        assert_eq!(single.encode(), "symbol");
        assert_eq!(ColumnLayout::parse(&layout.encode()), layout);
    }

    #[test]
    fn selection_follows_click_kinds() {
        let rows = ["A", "B", "C", "D", "E"];
        let set = |s: &Selection| s.roots().iter().map(String::as_str).collect::<String>();
        // (clicks before, click, kind, expected selection)
        let cases: [(&[(&str, ClickKind)], &str); 8] = [
            (&[("B", ClickKind::Plain)], "B"),
            (&[("B", ClickKind::Plain), ("B", ClickKind::Plain)], ""),
            (&[("B", ClickKind::Plain), ("D", ClickKind::Plain)], "D"),
            (&[("B", ClickKind::Plain), ("D", ClickKind::Toggle)], "BD"),
            (
                &[
                    ("B", ClickKind::Plain),
                    ("D", ClickKind::Toggle),
                    ("B", ClickKind::Toggle),
                ],
                "D",
            ),
            (&[("B", ClickKind::Plain), ("D", ClickKind::Range)], "BCD"),
            (&[("D", ClickKind::Plain), ("A", ClickKind::Range)], "ABCD"),
            (&[("C", ClickKind::Range)], "C"),
        ];
        for (clicks, expected) in cases {
            let mut selection = Selection::default();
            for (root, kind) in clicks {
                selection.click(&rows, root, *kind);
            }
            assert_eq!(set(&selection), expected, "{clicks:?}");
        }
        let mut selection = Selection::default();
        selection.click(&rows, "B", ClickKind::Plain);
        selection.click(&rows, "D", ClickKind::Range);
        selection.click(&rows, "E", ClickKind::Range);
        assert_eq!(set(&selection), "BCDE", "the range anchor stays on B");
    }

    #[test]
    fn header_checkbox_and_refresh_keep_selection_by_root() {
        let rows = ["A", "B", "C"];
        let mut selection = Selection::default();
        selection.toggle_all(&rows);
        assert!(selection.all_selected(&rows));
        selection.toggle_all(&rows);
        assert!(selection.roots().is_empty());
        selection.click(&rows, "A", ClickKind::Plain);
        selection.click(&rows, "C", ClickKind::Toggle);
        // A refresh adds a new row on top and drops B: A and C stay selected.
        let refreshed = ["N", "A", "C"];
        selection.retain_visible(&refreshed);
        assert_eq!(selection.roots().len(), 2);
        assert!(!selection.all_selected(&refreshed));
        // C leaves the visible set: it is dropped, and so is the range anchor.
        selection.retain_visible(&["N", "A"]);
        assert_eq!(selection.roots().iter().collect::<Vec<_>>(), ["A"]);
        selection.click(&["N", "A"], "N", ClickKind::Range);
        assert_eq!(selection.roots().iter().collect::<Vec<_>>(), ["N"]);
    }
}
