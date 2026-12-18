//! Global value groups: labelled order-identity values that prefill every new load test.
//!
//! A group is copied into a test's [`OrderMixConfig`] before the run, so the send loop never reads
//! it and editing a test never changes the group.

use serde::{Deserialize, Serialize};

use crate::store::Store;
use crate::{Result, invalid};

use super::config::{LoadConfig, OrderMixConfig, parse_load_additional_tags, validate_order_mix};

const KIND: &str = "load_globals";
const NAME: &str = "book";

/// The order-identity fields that one global group sets on a test.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoadGlobals {
    pub label: String,
    pub symbols: String,
    /// Comma-separated customer IDs; orders rotate through them.
    pub customer: String,
    pub account: String,
    pub additional_tags: String,
}

impl LoadGlobals {
    pub fn from_orders(label: &str, orders: &OrderMixConfig) -> Self {
        Self {
            label: label.trim().to_owned(),
            symbols: orders.symbols.clone(),
            customer: orders.customer.clone(),
            account: orders.account.clone(),
            additional_tags: orders.additional_tags.clone(),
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
        parse_load_additional_tags(&orders.additional_tags).map(drop)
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
    fn upsert(&mut self, mut group: LoadGlobals, make_default: bool) -> Result<()> {
        let label = group.label.trim().to_owned();
        group.label.clone_from(&label);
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
}
