//! Blotter columns, the column layout, and the row selection. The desktop UI and the web page
//! both render from [`BlotterColumn::ALL`]; the web page gets it from [`catalog_json`].

use std::collections::BTreeSet;

use fix_codec::write_utc_timestamp;

use super::inspect::BlotterOrder;

macro_rules! columns {
    ($($variant:ident = ($key:literal, $label:literal, $default:literal, $numeric:literal)),+ $(,)?) => {
        /// One blotter column. Declaration order is the default display order.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum BlotterColumn {
            $($variant,)+
        }

        impl BlotterColumn {
            pub const ALL: &[Self] = &[$(Self::$variant,)+];

            /// Stable key for saved layouts and the web page.
            pub const fn key(self) -> &'static str {
                match self { $(Self::$variant => $key,)+ }
            }

            pub const fn label(self) -> &'static str {
                match self { $(Self::$variant => $label,)+ }
            }

            pub const fn default_visible(self) -> bool {
                match self { $(Self::$variant => $default,)+ }
            }

            /// Numeric columns are right-aligned.
            pub const fn numeric(self) -> bool {
                match self { $(Self::$variant => $numeric,)+ }
            }
        }
    };
}

columns! {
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
    Actions = ("actions", "Actions", true, false),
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

impl BlotterColumn {
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|column| column.key() == key)
    }

    /// Plain text of the cell. Side, Status, and Actions have their own widgets; this gives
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
            Self::Actions => String::new(),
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
    let items: Vec<serde_json::Value> = BlotterColumn::ALL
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

/// The visible columns in display order. Actions is always visible and no column shows twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnLayout(Vec<BlotterColumn>);

impl Default for ColumnLayout {
    fn default() -> Self {
        Self(
            BlotterColumn::ALL
                .iter()
                .copied()
                .filter(|column| column.default_visible())
                .collect(),
        )
    }
}

impl ColumnLayout {
    /// Reads a comma-separated key list. Unknown and repeated keys are dropped. A value with
    /// no known key gives the default.
    pub fn parse(text: &str) -> Self {
        let mut columns = Vec::new();
        for column in text
            .split(',')
            .filter_map(|key| BlotterColumn::from_key(key.trim()))
        {
            if !columns.contains(&column) {
                columns.push(column);
            }
        }
        if columns.is_empty() {
            return Self::default();
        }
        if !columns.contains(&BlotterColumn::Actions) {
            columns.push(BlotterColumn::Actions);
        }
        Self(columns)
    }

    pub fn encode(&self) -> String {
        self.0
            .iter()
            .map(|column| column.key())
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn visible(&self) -> &[BlotterColumn] {
        &self.0
    }

    pub fn is_visible(&self, column: BlotterColumn) -> bool {
        self.0.contains(&column)
    }

    /// Hidden columns in catalog order.
    pub fn hidden(&self) -> Vec<BlotterColumn> {
        BlotterColumn::ALL
            .iter()
            .copied()
            .filter(|column| !self.is_visible(*column))
            .collect()
    }

    /// Shows or hides `column`. A shown column goes before Actions. Actions stays visible.
    pub fn set_visible(&mut self, column: BlotterColumn, visible: bool) {
        if column == BlotterColumn::Actions || visible == self.is_visible(column) {
            return;
        }
        if visible {
            let at = self
                .0
                .iter()
                .position(|c| *c == BlotterColumn::Actions)
                .unwrap_or(self.0.len());
            self.0.insert(at, column);
        } else {
            self.0.retain(|c| *c != column);
        }
    }

    /// Moves a visible column one place earlier (`up`) or later.
    pub fn shift(&mut self, column: BlotterColumn, up: bool) {
        let Some(at) = self.0.iter().position(|c| *c == column) else {
            return;
        };
        let to = if up {
            at.checked_sub(1)
        } else {
            Some(at + 1).filter(|to| *to < self.0.len())
        };
        if let Some(to) = to {
            self.0.swap(at, to);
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
                "Status", "Actions"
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
        assert_eq!(json[11]["default"], false);
    }

    #[test]
    fn layout_key_parse_handles_missing_unknown_and_duplicate_keys() {
        let default = ColumnLayout::default();
        let cases: [(&str, &[&str]); 7] = [
            ("", &[]),
            ("garbage,,nope", &[]),
            ("symbol,price", &["symbol", "price", "actions"]),
            (
                "symbol,old_key,symbol,price",
                &["symbol", "price", "actions"],
            ),
            ("actions,symbol", &["actions", "symbol"]),
            (" text , order_id ", &["text", "order_id", "actions"]),
            ("actions", &["actions"]),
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
    fn picker_hides_shows_and_moves_but_never_hides_actions() {
        let mut layout = ColumnLayout::default();
        layout.set_visible(BlotterColumn::Actions, false);
        assert!(layout.is_visible(BlotterColumn::Actions));
        layout.set_visible(BlotterColumn::Time, false);
        assert!(!layout.is_visible(BlotterColumn::Time));
        layout.set_visible(BlotterColumn::Text, true);
        let keys: Vec<_> = layout.visible().iter().map(|c| c.key()).collect();
        assert_eq!(keys[keys.len() - 2..], ["text", "actions"]);
        layout.shift(BlotterColumn::Text, true);
        layout.shift(BlotterColumn::ClOrdId, true);
        layout.shift(BlotterColumn::Actions, false);
        let keys: Vec<_> = layout.visible().iter().map(|c| c.key()).collect();
        assert_eq!(keys[0], "cl_ord_id");
        assert_eq!(keys[keys.len() - 3..], ["text", "status", "actions"]);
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
