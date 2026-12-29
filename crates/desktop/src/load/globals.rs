//! Global value groups: labelled order-identity values that prefill every new load test.
//!
//! A group is copied into a test's [`OrderMixConfig`] before the run, so the send loop never reads
//! it and editing a test never changes the group.

use serde::{Deserialize, Serialize};

use crate::counterparty::oms::SuiteProfile;
use crate::store::Store;
use crate::{Result, invalid};

use super::config::{LoadConfig, OrderMixConfig, parse_load_additional_tags, validate_order_mix};

const KIND: &str = "load_globals";
const NAME: &str = "book";

/// The order-identity fields that one global group sets on a test.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LoadGlobals {
    pub label: String,
    pub symbols: String,
    /// Comma-separated customer IDs; orders rotate through them.
    pub customer: String,
    pub account: String,
    pub additional_tags: String,
    /// The rest of the test profile of the same system, for the OMS regression suite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<SuiteProfile>,
}

pub(crate) fn first(list: &str) -> &str {
    list.split(',')
        .map(str::trim)
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

impl LoadGlobals {
    /// Reads an exported group.
    pub fn from_json(text: &str) -> Result<Self> {
        let value = serde_json::from_str(text)
            .map_err(|e| invalid(format!("The test profile is not valid: {e}")))?;
        let mut group = Self::from_value(value)?;
        group.normalize();
        group.validate()?;
        Ok(group)
    }

    /// Reads a group that a run uses once, so it needs no label. An unknown setting is an error,
    /// so a typing mistake shows.
    pub(crate) fn from_value(value: serde_json::Value) -> Result<Self> {
        const KEYS: [&str; 6] = [
            "label",
            "symbols",
            "customer",
            "account",
            "additional_tags",
            "suite",
        ];
        let unknown = value
            .as_object()
            .and_then(|map| map.keys().find(|key| !KEYS.contains(&key.as_str())));
        if let Some(key) = unknown {
            return Err(invalid(format!(
                "The test profile has an unknown setting {key:?}."
            )));
        }
        serde_json::from_value(value)
            .map_err(|e| invalid(format!("The test profile is not valid: {e}")))
    }

    /// The text that [`Self::from_json`] reads. A group that cannot be read back is an error.
    pub fn to_json(&self) -> Result<String> {
        let mut group = self.clone();
        group.normalize();
        group.validate()?;
        serde_json::to_string_pretty(&group).map_err(|e| invalid(e.to_string()))
    }

    /// Values that load tests and the regression suite share are kept once, in the group itself.
    /// A regression form edits them in the suite, see [`Self::for_suite`].
    fn normalize(&mut self) {
        self.label = self.label.trim().to_owned();
        let Some(suite) = &mut self.suite else {
            return;
        };
        suite.drop_blank_levels();
        if self.symbols.trim().is_empty() {
            self.symbols = suite.system.symbol().unwrap_or_default();
        }
        let first = first(&self.symbols);
        if suite.system.normal.trim() == first {
            suite.system.normal.clear();
        }
        for (shared, own) in [
            (&mut self.account, &mut suite.all.account),
            (&mut self.customer, &mut suite.all.customer),
        ] {
            if shared.trim().is_empty() {
                *shared = std::mem::take(own);
            }
        }
    }

    /// The group as a regression form edits it, with the shared values in the suite. A run needs
    /// an instrument, a quantity and a price, so a blank one gets a value that the operator can
    /// see and change.
    #[must_use]
    pub fn for_suite(mut self) -> Self {
        let first = first(&self.symbols);
        let suite = self.suite.get_or_insert_default();
        for (value, start) in [
            (
                &mut suite.system.normal,
                if first.is_empty() { "AAPL" } else { first },
            ),
            (&mut suite.all.qty, "100"),
            (&mut suite.all.price, "100.25"),
        ] {
            if value.trim().is_empty() {
                start.clone_into(value);
            }
        }
        for (shared, own) in [
            (&mut self.account, &mut suite.all.account),
            (&mut self.customer, &mut suite.all.customer),
        ] {
            if own.trim().is_empty() {
                *own = std::mem::take(shared);
            }
        }
        self
    }

    pub fn from_orders(label: &str, orders: &OrderMixConfig) -> Self {
        Self {
            label: label.trim().to_owned(),
            symbols: orders.symbols.clone(),
            customer: orders.customer.clone(),
            account: orders.account.clone(),
            additional_tags: orders.additional_tags.clone(),
            suite: None,
        }
    }

    pub fn apply_to(&self, orders: &mut OrderMixConfig) {
        orders.symbols.clone_from(&self.symbols);
        orders.customer.clone_from(&self.customer);
        orders.account.clone_from(&self.account);
        orders.additional_tags.clone_from(&self.additional_tags);
    }

    fn validate(&self) -> Result<()> {
        if self.label.is_empty() || self.label.chars().count() > 80 {
            return Err(invalid("Enter a group label (1 to 80 characters)."));
        }
        let mut orders = OrderMixConfig::default();
        self.apply_to(&mut orders);
        validate_order_mix(&orders)?;
        parse_load_additional_tags(&orders.additional_tags)?;
        self.suite.as_ref().map_or(Ok(()), SuiteProfile::validate)
    }
}

/// All saved groups and the label of the group that prefills new tests.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoadGlobalsBook {
    /// Empty when no group is the default. Otherwise always the label of a group in `groups`.
    #[serde(default)]
    pub default_label: String,
    #[serde(default)]
    pub groups: Vec<LoadGlobals>,
}

impl LoadGlobalsBook {
    pub fn group(&self, label: &str) -> Option<&LoadGlobals> {
        self.groups.iter().find(|g| g.label == label)
    }

    pub fn default_group(&self) -> Option<&LoadGlobals> {
        self.group(&self.default_label)
    }

    /// Adds or replaces the group with the same label. The first group saved becomes the default.
    /// A group from a load test has no suite settings, so the saved ones stay.
    fn upsert(&mut self, mut group: LoadGlobals, make_default: bool) -> Result<()> {
        group.normalize();
        let label = group.label.clone();
        if group.suite.is_none() {
            group.suite = self.group(&label).and_then(|saved| saved.suite.clone());
        }
        group.validate()?;
        self.groups.retain(|g| g.label != label);
        self.groups.push(group);
        self.groups.sort_by(|a, b| a.label.cmp(&b.label));
        if make_default || self.default_group().is_none() {
            self.default_label = label;
        }
        Ok(())
    }

    fn remove(&mut self, label: &str) {
        self.groups.retain(|g| g.label != label);
        if self.default_group().is_none() {
            self.default_label.clear();
        }
    }
}

pub fn load_book(store: &Store) -> Result<LoadGlobalsBook> {
    store.get_kv(KIND, NAME).map_or_else(
        || Ok(LoadGlobalsBook::default()),
        |payload| {
            serde_json::from_str(&payload)
                .map_err(|err| invalid(format!("Saved global groups are unreadable: {err}")))
        },
    )
}

fn store_book(store: &Store, book: &LoadGlobalsBook) -> Result<()> {
    let payload = serde_json::to_string(book)
        .map_err(|err| invalid(format!("Failed to serialize global groups: {err}")))?;
    store.put_kv(KIND, NAME, &payload)
}

pub fn save_group(store: &Store, group: LoadGlobals, make_default: bool) -> Result<()> {
    let mut book = load_book(store)?;
    book.upsert(group, make_default)?;
    store_book(store, &book)
}

pub fn delete_group(store: &Store, label: &str) -> Result<()> {
    let mut book = load_book(store)?;
    book.remove(label);
    store_book(store, &book)
}

/// The group that prefills new tests. An unreadable book prefills nothing.
pub fn default_group(store: &Store) -> Option<LoadGlobals> {
    load_book(store).ok()?.default_group().cloned()
}

/// The settings a new test starts from: built-in defaults with the default group applied.
pub fn new_config(store: &Store) -> LoadConfig {
    let mut config = LoadConfig::default();
    if let Some(group) = default_group(store) {
        group.apply_to(&mut config.orders);
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(label: &str, symbols: &str) -> LoadGlobals {
        LoadGlobals {
            label: label.into(),
            symbols: symbols.into(),
            customer: "CUST-1".into(),
            account: "ACC-1".into(),
            additional_tags: "100=XNYS".into(),
            suite: None,
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("globals.sqlite3")).unwrap();
        (dir, store)
    }

    #[test]
    fn new_tests_start_from_the_default_group() {
        let (_dir, store) = store();
        assert_eq!(new_config(&store), LoadConfig::default());
        save_group(&store, group("UAT", "IBM,ORCL"), false).unwrap();
        let config = new_config(&store);
        assert_eq!(config.orders.symbols, "IBM,ORCL");
        assert_eq!(config.orders.customer, "CUST-1");
        assert_eq!(config.orders.account, "ACC-1");
        assert_eq!(config.orders.additional_tags, "100=XNYS");
        assert_eq!(config.orders.qty_min, LoadConfig::default().orders.qty_min);
    }

    #[test]
    fn first_saved_group_is_default_until_another_is_chosen() {
        let (_dir, store) = store();
        save_group(&store, group("UAT", "IBM"), false).unwrap();
        save_group(&store, group("Perf", "SPY"), false).unwrap();
        assert_eq!(load_book(&store).unwrap().default_label, "UAT");
        save_group(&store, group("Perf", "QQQ"), true).unwrap();
        let book = load_book(&store).unwrap();
        assert_eq!(book.default_label, "Perf");
        assert_eq!(book.default_group().unwrap().symbols, "QQQ");
        assert_eq!(book.groups.len(), 2);
    }

    #[test]
    fn editing_a_test_never_changes_its_group() {
        let (_dir, store) = store();
        save_group(&store, group("UAT", "IBM"), false).unwrap();
        let mut config = new_config(&store);
        config.orders.symbols = "TSLA".into();
        config.orders.customer = "OTHER".into();
        assert_eq!(load_book(&store).unwrap().groups[0].symbols, "IBM");
    }

    #[test]
    fn deleting_the_default_group_clears_the_default() {
        let (_dir, store) = store();
        save_group(&store, group("UAT", "IBM"), false).unwrap();
        save_group(&store, group("Perf", "SPY"), false).unwrap();
        delete_group(&store, "UAT").unwrap();
        let book = load_book(&store).unwrap();
        assert_eq!(book.default_label, "");
        assert_eq!(new_config(&store), LoadConfig::default());
    }

    #[test]
    fn groups_are_checked_with_the_same_rules_as_a_run() {
        let (_dir, store) = store();
        for bad in [
            group("", "IBM"),
            group("UAT", ""),
            LoadGlobals {
                additional_tags: "not-a-tag".into(),
                ..group("UAT", "IBM")
            },
            LoadGlobals {
                customer: "A\u{1}B".into(),
                ..group("UAT", "IBM")
            },
        ] {
            assert!(save_group(&store, bad, false).is_err());
        }
        assert_eq!(load_book(&store).unwrap(), LoadGlobalsBook::default());
    }

    fn with_suite(label: &str) -> LoadGlobals {
        let suite = serde_json::json!({
            "system": { "normal": "55=IBM;48=US4592001014;22=4" },
            "all": { "qty": "200", "price": "10", "account": "SUITE", "customer": "CUST-9" },
            "groups": { "cancel": { "account": "GROUP" }, "race": { "qty": " " } },
            "scenarios": { "new_ack": { "side": "2" } },
        });
        LoadGlobals {
            label: label.into(),
            suite: Some(serde_json::from_value(suite).unwrap()),
            ..LoadGlobals::default()
        }
    }

    #[test]
    fn a_group_saved_before_suites_existed_is_still_read() {
        let (_dir, store) = store();
        let old = r#"{"default_label":"UAT","groups":[{"label":"UAT","symbols":"IBM",
            "customer":"C","account":"A","additional_tags":"100=XNYS"}]}"#;
        store.put_kv(KIND, NAME, old).unwrap();
        let saved = default_group(&store).unwrap();
        assert_eq!((saved.symbols.as_str(), &saved.suite), ("IBM", &None));
        let form = saved.for_suite().suite.unwrap();
        assert_eq!(form.system.normal, "IBM");
        assert_eq!(form.all.account, "A");
        assert_eq!(
            (form.all.qty.as_str(), form.all.price.as_str()),
            ("100", "100.25")
        );
    }

    #[test]
    fn a_suite_group_feeds_load_tests_and_a_load_test_keeps_its_suite() {
        let (_dir, store) = store();
        save_group(&store, with_suite(" UAT "), true).unwrap();
        let orders = new_config(&store).orders;
        assert_eq!(orders.symbols, "IBM");
        assert_eq!(
            (orders.account.as_str(), orders.customer.as_str()),
            ("SUITE", "CUST-9")
        );
        let saved = default_group(&store).unwrap().suite.unwrap();
        assert_eq!(
            (saved.all.account.as_str(), saved.all.qty.as_str()),
            ("", "200")
        );
        assert_eq!(saved.groups.len(), 1, "A blank level is not saved.");

        let from_load = LoadGlobals::from_orders(
            "UAT",
            &OrderMixConfig {
                symbols: "IBM,ORCL".into(),
                ..orders
            },
        );
        save_group(&store, from_load, false).unwrap();
        let after = default_group(&store).unwrap();
        assert_eq!(after.symbols, "IBM,ORCL");
        assert_eq!(after.suite, Some(saved));
    }

    #[test]
    fn a_regression_form_changes_and_clears_the_shared_values() {
        let (_dir, store) = store();
        save_group(&store, group("UAT", "IBM"), true).unwrap();
        let mut form = default_group(&store).unwrap().for_suite();
        let suite = form.suite.as_mut().unwrap();
        suite.all.account = "ACC-2".into();
        suite.all.customer.clear();
        save_group(&store, form, true).unwrap();
        let saved = default_group(&store).unwrap();
        assert_eq!(
            (saved.account.as_str(), saved.customer.as_str()),
            ("ACC-2", "")
        );
        // The instrument follows the shared symbol until the suite names another one.
        assert_eq!(saved.suite.unwrap().system.normal, "");
    }

    #[test]
    fn an_exported_group_reads_back_as_the_same_group() {
        let text = with_suite("UAT").to_json().unwrap();
        let read = LoadGlobals::from_json(&text).unwrap();
        assert_eq!(read.to_json().unwrap(), text);
        assert_eq!(read.account, "SUITE");
        assert!(with_suite("").to_json().is_err());
        let mut wrong = with_suite("UAT");
        wrong.suite.as_mut().unwrap().all.side = "X".into();
        assert!(wrong.to_json().is_err());
        assert!(LoadGlobals::from_json("[]").is_err());
        assert!(LoadGlobals::from_json("{").is_err());
    }
}
