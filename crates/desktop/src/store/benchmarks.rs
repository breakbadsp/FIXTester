use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::{Result, invalid};

const REPORT: &str = "load_report";
const DATA: &str = "load_measurements";
const MAX_SAVED_REPORTS: usize = 30;

impl Store {
    pub(crate) fn save_benchmark(&self, id: &str, report: &str, data: &str) -> Result<()> {
        let tx = self.write_transaction()?;
        tx.execute(
            "INSERT INTO workstation_store(kind,name,payload) VALUES (?1,?3,?4),(?2,?3,?5)",
            params![REPORT, DATA, id, report, data],
        )?;
        tx.execute(
            "DELETE FROM workstation_store WHERE kind IN (?1,?2) AND name IN
             (SELECT name FROM workstation_store WHERE kind=?1 ORDER BY name DESC LIMIT -1 OFFSET ?3)",
            params![REPORT, DATA, MAX_SAVED_REPORTS],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn benchmark_reports(&self) -> Result<Vec<(String, String)>> {
        self.list_kv(REPORT)
    }

    pub(crate) fn benchmark_report(&self, id: &str) -> Result<String> {
        self.benchmark_payload(REPORT, id)
    }

    pub(crate) fn benchmark_measurements(&self, id: &str) -> Result<String> {
        self.benchmark_payload(DATA, id)
    }

    fn benchmark_payload(&self, kind: &str, id: &str) -> Result<String> {
        self.connection
            .query_row(
                "SELECT payload FROM workstation_store WHERE kind=?1 AND name=?2",
                params![kind, id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| invalid("Benchmark report or measurements unavailable."))
    }

    pub(crate) fn delete_benchmark(&self, id: &str) -> Result<()> {
        let tx = self.write_transaction()?;
        tx.execute(
            "DELETE FROM workstation_store WHERE kind IN (?1,?2) AND name=?3",
            params![REPORT, DATA, id],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn retention_and_deletion_remove_both_parts_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reports.db");
        let store = Store::open(&path).unwrap();
        for n in 0..=30 {
            store
                .save_benchmark(&format!("run-{n:013}"), "report", "data")
                .unwrap();
        }
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.benchmark_reports().unwrap().len(), 30);
        assert!(store.benchmark_report("run-0000000000000").is_err());
        assert!(store.benchmark_measurements("run-0000000000000").is_err());
        let newest = "run-0000000000030";
        assert_eq!(store.benchmark_reports().unwrap()[0].0, newest);
        assert_eq!(store.benchmark_measurements(newest).unwrap(), "data");
        store.delete_benchmark(newest).unwrap();
        assert!(store.benchmark_report(newest).is_err());
        assert!(store.benchmark_measurements(newest).is_err());
    }
}
