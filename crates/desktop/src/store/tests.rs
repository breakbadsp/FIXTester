#![allow(clippy::unwrap_used)]

use std::sync::{Barrier, mpsc};
use std::thread;

use super::*;

fn profile(index: usize) -> Profile {
    Profile {
        name: format!("History {index}"),
        version: Version::Fix44,
        sender: format!("TEST{index}"),
        target: "PEER".into(),
        role: Role::Initiator,
        address: "127.0.0.1:9876".parse().unwrap(),
        heartbeat: 30,
        dictionary: None,
    }
}

#[test]
fn loopback_pair_needs_two_free_profile_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("pair.db")).unwrap();
    for index in 0..127 {
        store.save_profile(None, &profile(index)).unwrap();
    }
    assert!(store.create_loopback_pair().is_err());
    assert_eq!(store.profiles().unwrap().len(), 127);
}

fn append(store: &mut Store, id: i64, time: UtcMillis, raw: &[u8], sequence: u64) -> Result<()> {
    store.commit(
        id,
        &Transition {
            time,
            checkpoint: Checkpoint {
                seq: SequenceNumbers {
                    next_sender: sequence,
                    next_target: sequence,
                },
                reset: Reset::None,
            },
            received: Some(Packet {
                raw,
                direction: Direction::Received,
                status: "Incomplete frame",
            }),
            outgoing: &[],
            values: None,
            dialect: Version::Fix44.into(),
        },
    )?;
    Ok(())
}

fn stored_bytes(store: &Store, id: i64) -> Vec<Vec<u8>> {
    store
        .history(id, &Filter::default(), None)
        .unwrap()
        .into_iter()
        .map(|row| row.raw)
        .collect()
}

struct BlockedWriter {
    entered: Option<mpsc::Sender<()>>,
    resume: mpsc::Receiver<()>,
    output: Vec<u8>,
}

impl Write for BlockedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).map_err(std::io::Error::other)?;
            self.resume
                .recv_timeout(Duration::from_secs(10))
                .map_err(std::io::Error::other)?;
        }
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn truncate_checkpoint(store: &Store) -> (u32, u32, u32) {
    store
        .connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
}

#[test]
fn purge_and_checkpoint_complete_while_export_destination_is_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("test.db");
    let mut exporter = Store::open(&database).unwrap();
    let purger = Store::open(&database).unwrap();
    let id = exporter.save_profile(None, &profile(1)).unwrap();
    let time = now();
    let mut expected = Vec::new();
    let count = (PAGE_ROWS * 2 + 1) as usize;
    for i in 0..count {
        let raw = format!("Captured bytes {i:08000}\x01");
        append(&mut exporter, id, time, raw.as_bytes(), 1).unwrap();
        expected.extend_from_slice(raw.as_bytes());
    }

    let (entered, blocked) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let writer = thread::spawn(move || {
        let mut sink = BlockedWriter {
            entered: Some(entered),
            resume: wait,
            output: Vec::new(),
        };
        let records = exporter
            .write_export(id, &Filter::default(), &mut sink)
            .unwrap();
        (records, sink.output)
    });
    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
    while !purger.purge_before(time.0 + 1).unwrap() {}
    assert_eq!(stored_bytes(&purger, id).len(), 0);
    assert!(purger.wal_len().unwrap() > 0);
    assert_eq!(truncate_checkpoint(&purger), (0, 0, 0));
    assert_eq!(purger.wal_len().unwrap(), 0);
    resume.send(()).unwrap();
    assert_eq!(writer.join().unwrap(), (count, expected));
}

const FIXTURE_CHARGE: usize = 144 + 8;
const SMALL: HistoryLimits = HistoryLimits {
    soft: 2 * FIXTURE_CHARGE,
    hard: 3 * FIXTURE_CHARGE,
    ..LIMITS
};

#[test]
fn hard_admission_and_soft_maintenance_remove_oldest_without_resetting_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_limits(&dir.path().join("quota.db"), SMALL).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let other = store.save_profile(None, &profile(2)).unwrap();
    store.arm_reset(other).unwrap();
    let time = now();
    for step in 1..=3 {
        append(
            &mut store,
            id,
            time,
            format!("row{step:05}").as_bytes(),
            step + 1,
        )
        .unwrap();
    }
    assert_eq!(history_bytes(&store.connection).unwrap(), SMALL.hard);
    assert_eq!(stored_bytes(&store, id).len(), 3);
    append(&mut store, id, time, b"row00004", 5).unwrap();
    assert_eq!(
        stored_bytes(&store, id),
        [b"row00004", b"row00003", b"row00002"]
    );
    assert!(store.purge().unwrap());
    assert_eq!(history_bytes(&store.connection).unwrap(), SMALL.soft);
    assert_eq!(stored_bytes(&store, id), [b"row00004", b"row00003"]);

    let huge = vec![b'X'; SMALL.hard];
    assert!(append(&mut store, id, time, &huge, 6).is_err());
    assert_eq!(stored_bytes(&store, id), [b"row00004", b"row00003"]);
    assert_eq!(store.checkpoint(id).unwrap().seq.next_sender, 5);
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 5);
    assert_eq!(store.checkpoint(other).unwrap().reset, Reset::Armed);
    assert_eq!(store.profiles().unwrap().len(), 2);
}

#[test]
fn history_ledger_and_checkpoint_agree_across_concurrent_writers() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("quota.db");
    let mut store = Store::open_with_limits(&db, SMALL).unwrap();
    let ids = [
        store.save_profile(None, &profile(1)).unwrap(),
        store.save_profile(None, &profile(2)).unwrap(),
    ];
    let mut workers = Vec::new();
    let barrier = std::sync::Arc::new(Barrier::new(ids.len()));
    for id in ids {
        let db = db.clone();
        let barrier = barrier.clone();
        workers.push(thread::spawn(move || {
            let mut connection = Store::open_with_limits(&db, SMALL).unwrap();
            barrier.wait();
            for step in 1..=24 {
                append(&mut connection, id, now(), b"row00000", step + 1).unwrap();
                assert!(history_bytes(&connection.connection).unwrap() <= SMALL.hard);
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    let count: usize = ids.iter().map(|&id| stored_bytes(&store, id).len()).sum();
    assert_eq!(count, 3);
    assert_eq!(
        history_bytes(&store.connection).unwrap(),
        count * FIXTURE_CHARGE
    );
    for id in ids {
        assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 25);
    }
}

#[test]
fn version_zero_migration_charges_existing_rows_and_preserves_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("old.db");
    let legacy = Connection::open(&db).unwrap();
    legacy.execute_batch(SCHEMA).unwrap();
    legacy.execute(
        "INSERT INTO profile(id,name,version,sender,target,role,address,heartbeat,next_send,next_receive,reset)
         VALUES(1,'Old profile','FIX.4.4','US','THEM',0,'127.0.0.1:9876',30,88,93,1)", [],
    ).unwrap();
    for step in 1..=4 {
        legacy.execute(
            "INSERT INTO history(profile,time_ms,direction,kind,seq,summary,status,raw,transferred,application)
             VALUES(1,?1,0,'','','','Incomplete frame',?2,8,0)",
            params![now().0, format!("row{step:05}").as_bytes()],
        ).unwrap();
    }
    drop(legacy);

    for _ in 0..2 {
        let store = Store::open_with_limits(&db, SMALL).unwrap();
        assert_eq!(history_bytes(&store.connection).unwrap(), SMALL.soft);
        assert_eq!(stored_bytes(&store, 1), [b"row00004", b"row00003"]);
        let checkpoint = store.checkpoint(1).unwrap();
        assert_eq!(checkpoint.seq.next_sender, 88);
        assert_eq!(checkpoint.seq.next_target, 93);
        assert_eq!(checkpoint.reset, Reset::Armed);
    }
}

#[test]
fn wal_pressure_stops_writes_until_a_pinned_reader_releases() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("wal.db");
    let limits = HistoryLimits {
        wal_pressure: 96 * 1024,
        ..LIMITS
    };
    let mut store = Store::open_with_limits(&db, limits).unwrap();
    store
        .connection
        .busy_timeout(Duration::from_millis(50))
        .unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    assert_eq!(truncate_checkpoint(&store), (0, 0, 0));
    let reader = Connection::open(&db).unwrap();
    let snapshot = reader.unchecked_transaction().unwrap();
    let read_sequence = || {
        snapshot
            .query_row("SELECT next_send FROM profile", [], |row| {
                row.get::<_, u64>(0)
            })
            .unwrap()
    };
    assert_eq!(read_sequence(), 1);
    let stop = (2..100)
        .find(|&seq| append(&mut store, id, now(), b"received", seq).is_err())
        .unwrap();
    let pinned_size = store.wal_len().unwrap();
    assert!(pinned_size >= limits.wal_pressure);
    assert!(pinned_size < 2 * limits.wal_pressure);
    assert_eq!(read_sequence(), 1);
    assert_eq!(store.checkpoint(id).unwrap().seq.next_sender, stop - 1);
    assert!(append(&mut store, id, now(), b"received", stop).is_err());
    assert_eq!(store.wal_len().unwrap(), pinned_size);
    drop(snapshot);

    append(&mut store, id, now(), b"received", stop).unwrap();
    assert_eq!(store.checkpoint(id).unwrap().seq.next_sender, stop);
    assert!(store.wal_len().unwrap() < limits.wal_pressure);
}

#[test]
fn wire_text_and_payload_share_the_quota_with_transfer_metadata() {
    let mut encoder = fix_codec::Encoder::new(1024);
    let mut body = encoder.start(b"D");
    body.field_u64(34, 7).field(11, b"DEMO");
    let raw = body.finish(b"FIX.4.4").unwrap();
    let charge = 144 + raw.len() + "D".len() + "7".len() + "DEMO".len();
    let limits = HistoryLimits {
        soft: charge,
        hard: charge,
        ..LIMITS
    };
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_limits(&dir.path().join("metadata.db"), limits).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let rows = store
        .commit(
            id,
            &Transition {
                time: now(),
                checkpoint: store.checkpoint(id).unwrap(),
                received: None,
                outgoing: &[raw],
                values: None,
                dialect: Version::Fix44.into(),
            },
        )
        .unwrap();
    assert_eq!(history_bytes(&store.connection).unwrap(), charge);
    store.finish_write(rows.ids()[0], 5, false).unwrap();
    assert_eq!(history_bytes(&store.connection).unwrap(), charge);
    let history = store.history(id, &Filter::default(), None).unwrap();
    assert_eq!(history[0].transferred, 5);
    assert_eq!(history[0].raw, raw);
}

#[test]
fn in_flight_rows_survive_retention_and_quota_from_another_connection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pinned.db");
    let mut sender = Store::open_with_limits(&path, SMALL).unwrap();
    let mut other = sender.connector()().unwrap();
    let id = sender.save_profile(None, &profile(1)).unwrap();
    let other_id = other.save_profile(None, &profile(2)).unwrap();
    let checkpoint = sender.checkpoint(id).unwrap();
    let time = now();
    let pending = sender
        .commit(
            id,
            &Transition {
                time,
                checkpoint,
                received: None,
                outgoing: &[b"pending1", b"pending2", b"pending3"],
                values: None,
                dialect: Version::Fix44.into(),
            },
        )
        .unwrap();
    assert_eq!(history_bytes(&sender.connection).unwrap(), SMALL.hard);
    assert!(other.purge_before(time.0 + 1).unwrap());
    other.purge().unwrap();
    assert_eq!(
        stored_bytes(&other, id),
        [b"pending3", b"pending2", b"pending1"]
    );
    let error = append(&mut other, other_id, time, b"new-data", 2).unwrap_err();
    assert!(error.to_string().contains("Pending FIX writes"));
    assert_eq!(other.checkpoint(other_id).unwrap().seq.next_sender, 1);

    sender.finish_write(pending.ids()[0], 8, true).unwrap();
    assert!(sender.finish_write(pending.ids()[0], 8, true).is_err());
    // The other frames did not reach TCP. Dropping the failed batch unpins them.
    drop(pending);
    append(&mut other, other_id, time, b"new-data", 2).unwrap();
    let rows = other.history(id, &Filter::default(), None).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.status == "Unconfirmed"));
    assert!(other.purge_before(time.0 + 1).unwrap());
    assert_eq!(stored_bytes(&sender, id).len(), 0);
    assert!(sender.finish_write(-1, 0, false).is_err());
}

/// An age purge on another connection, and its result after the next WAL
/// commit on this thread.
#[derive(Default)]
struct PurgeAfterCommit {
    other: Option<(Store, u64)>,
    result: Option<Result<bool>>,
}

thread_local! {
    static PURGE_AFTER_COMMIT: std::cell::RefCell<PurgeAfterCommit> =
        std::cell::RefCell::default();
}

/// SQLite calls the WAL hook after a commit releases the write lock and
/// before `Store::commit` returns: the first moment another connection can
/// purge the new rows.
#[allow(clippy::unnecessary_wraps)] // The type of a rusqlite WAL hook.
fn purge_after_commit(_: &rusqlite::hooks::Wal, _: std::ffi::c_int) -> rusqlite::Result<()> {
    PURGE_AFTER_COMMIT.with_borrow_mut(|purge| {
        if let Some((other, cutoff)) = &purge.other {
            purge.result = Some(other.purge_before(*cutoff));
        }
    });
    Ok(())
}

/// `LiveRowsSurvive`: `Store::commit` pins its outgoing rows before the
/// commit makes them visible to a purge on another connection.
#[test]
fn outgoing_rows_are_pinned_before_the_commit_releases_the_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("publication.db");
    let mut sender = Store::open_with_limits(&path, SMALL).unwrap();
    let other = sender.connector()().unwrap();
    let id = sender.save_profile(None, &profile(1)).unwrap();
    let time = now();
    PURGE_AFTER_COMMIT.set(PurgeAfterCommit {
        other: Some((other, time.0 + 1)),
        result: None,
    });
    sender.connection.wal_hook(Some(purge_after_commit));
    let pending = sender
        .commit(
            id,
            &Transition {
                time,
                checkpoint: sender.checkpoint(id).unwrap(),
                received: None,
                outgoing: &[b"pending1"],
                values: None,
                dialect: Version::Fix44.into(),
            },
        )
        .unwrap();
    sender.connection.wal_hook(None);
    let purge = PURGE_AFTER_COMMIT.take();
    assert!(
        purge.result.unwrap().unwrap(),
        "the purge ran after the commit"
    );
    assert_eq!(stored_bytes(&sender, id), [b"pending1"]);

    // The same purge removes the row when it has no pin.
    drop(pending);
    let (other, cutoff) = purge.other.unwrap();
    assert!(other.purge_before(cutoff).unwrap());
    assert_eq!(stored_bytes(&sender, id).len(), 0);
}

#[test]
fn interrupted_send_is_not_pinned_after_the_app_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("restart.db");
    let time = now();
    let mut old = Store::open_with_limits(&db, SMALL).unwrap();
    let id = old.save_profile(None, &profile(1)).unwrap();
    let pending = old
        .commit(
            id,
            &Transition {
                time,
                checkpoint: old.checkpoint(id).unwrap(),
                received: None,
                outgoing: &[b"pending1"],
                values: None,
                dialect: Version::Fix44.into(),
            },
        )
        .unwrap();
    drop(old);

    // A new app instance has no previous in-memory pins.
    let reopened = Store::open_with_limits(&db, SMALL).unwrap();
    assert_eq!(
        reopened.history(id, &Filter::default(), None).unwrap()[0].status,
        "Unconfirmed"
    );
    assert!(reopened.purge_before(time.0 + 1).unwrap());
    assert_eq!(stored_bytes(&reopened, id).len(), 0);
    drop(pending);
}

#[test]
fn full_legacy_database_reclaims_history_pages_before_quota_setup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("full-legacy.db");
    let limits = HistoryLimits {
        max_pages: 32,
        ..LIMITS
    };
    let legacy = Connection::open(&path).unwrap();
    legacy.pragma_update(None, "page_size", 4096).unwrap();
    legacy
        .pragma_update(None, "max_page_count", limits.max_pages)
        .unwrap();
    legacy.execute_batch(SCHEMA).unwrap();
    legacy.execute(
        "INSERT INTO profile(id,name,version,sender,target,role,address,heartbeat,next_send,next_receive,reset)
         VALUES(1,'Old profile','FIX.4.4','US','THEM',0,'127.0.0.1:9876',30,21,51,1)", [],
    ).unwrap();
    let insert = "INSERT INTO history(profile,time_ms,direction,kind,seq,summary,status,raw,transferred,application)
                  VALUES(1,?1,0,'','','','Incomplete frame',?2,4096,0)";
    let raw = vec![b'x'; 4096];
    let mut total = 0;
    for _ in 0..limits.max_pages {
        match legacy.execute(insert, params![now().0, raw]) {
            Ok(_) => total += 1,
            Err(error) => {
                assert_eq!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DiskFull)
                );
                break;
            }
        }
    }
    assert!(total > MIGRATION_TRIM_ROWS);
    let first_attempt = legacy.unchecked_transaction().unwrap();
    assert_eq!(
        first_attempt
            .execute_batch(QUOTA_SCHEMA)
            .unwrap_err()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    drop(first_attempt);
    assert_eq!(schema_version(&legacy).unwrap(), 0);
    drop(legacy);

    for _ in 0..2 {
        let store = Store::open_with_limits(&path, limits).unwrap();
        assert_eq!(schema_version(&store.connection).unwrap(), SCHEMA_VERSION);
        let retained = store.history(1, &Filter::default(), None).unwrap();
        assert_eq!(retained.len(), total - MIGRATION_TRIM_ROWS);
        assert_eq!(
            retained.last().unwrap().id,
            i64::try_from(MIGRATION_TRIM_ROWS + 1).unwrap()
        );
        let saved = store.checkpoint(1).unwrap();
        assert_eq!(saved.seq.next_sender, 21);
        assert_eq!(saved.seq.next_target, 51);
        assert_eq!(saved.reset, Reset::Armed);
        assert_eq!(store.profiles().unwrap()[0].profile.name, "Old profile");
    }
}

#[test]
fn symlink_uses_sqlites_wal_filename() {
    let dir = tempfile::tempdir().unwrap();
    let actual = dir.path().join("actual.db");
    let alias = dir.path().join("alias.db");
    let real = Store::open(&actual).unwrap();
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    let mut linked = Store::open(&alias).unwrap();
    linked.save_profile(None, &profile(1)).unwrap();
    assert_eq!(linked.wal, real.wal);
    assert!(linked.wal_len().unwrap() > 0);
    assert_eq!(linked.wal_len().unwrap(), real.wal_len().unwrap());
}

#[test]
fn wal_metadata_fault_has_a_database_error_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("metadata.db")).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let broken = dir.path().join("metadata-loop");
    std::os::unix::fs::symlink(&broken, &broken).unwrap();
    store.wal = broken;
    let err = append(&mut store, id, now(), b"received", 2).unwrap_err();
    let crate::Error::Database(error) = err else {
        panic!("Expected a database error, got {err}")
    };
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    assert!(error.to_string().contains("metadata-loop"));
    assert!(error.to_string().contains("os error"));
    assert_eq!(store.checkpoint(id).unwrap().seq.next_sender, 1);
}

#[test]
fn wal_crossing_threshold_before_write_lock_retries_after_checkpoint() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static WAITING: AtomicBool = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("race.db");
    let limits = HistoryLimits {
        wal_pressure: 48 * 1024,
        ..LIMITS
    };
    let holder = Store::open(&db).unwrap();
    let mut waiter = Store::open_with_limits(&db, limits).unwrap();
    let id = truncate_checkpoint(&holder);
    assert_eq!(id, (0, 0, 0));
    waiter
        .connection
        .busy_handler(Some(|n| {
            WAITING.store(true, Ordering::Release);
            thread::sleep(Duration::from_millis(1));
            n < 3000
        }))
        .unwrap();
    let lock = holder.write_transaction().unwrap();
    let thread = thread::spawn(move || waiter.save_profile(None, &profile(1)));
    let start = std::time::Instant::now();
    while !WAITING.load(Ordering::Acquire) {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(1));
    }
    // Dirty enough pages to move the WAL past the gate before the waiter gets the lock.
    lock.execute_batch(
        "CREATE TABLE wal_race_fixture(bytes BLOB);
        INSERT INTO wal_race_fixture VALUES(zeroblob(65536));",
    )
    .unwrap();
    lock.commit().unwrap();
    let saved = thread.join().unwrap().unwrap();
    assert_eq!(holder.profiles().unwrap()[0].id, saved);
    assert!(holder.wal_len().unwrap() < limits.wal_pressure);
}

#[test]
fn dropping_one_batch_keeps_the_reused_id_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("pins.db")).unwrap();
    let failed = store.protect(vec![7]);
    let active = store.protect(vec![7]);
    drop(failed);
    assert_eq!(store.pinned_ids(), "[7]");
    drop(active);
    assert_eq!(store.pinned_ids(), "[]");
}

#[test]
fn v1_database_migrates_order_values_customer_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    let v1 = Connection::open(&path).unwrap();
    v1.execute_batch("PRAGMA page_size=4096; PRAGMA journal_mode=WAL;")
        .unwrap();
    v1.execute_batch(SCHEMA).unwrap();
    v1.execute_batch(QUOTA_SCHEMA).unwrap();
    assert_eq!(schema_version(&v1).unwrap(), 1);
    v1.execute(
        "INSERT INTO profile(id,name,version,sender,target,role,address,heartbeat)
         VALUES(1,'V1','FIX.4.4','BUY','SELL',0,'127.0.0.1:9876',30)",
        [],
    )
    .unwrap();
    v1.execute(
        "INSERT INTO order_values(profile,symbol,side,quantity,price,recent)
         VALUES(1,'AAPL','1','10','150.00',1)",
        [],
    )
    .unwrap();
    drop(v1);

    let store = Store::open(&path).unwrap();
    assert_eq!(schema_version(&store.connection).unwrap(), SCHEMA_VERSION);
    let recalled = store.last_values(1, Some("AAPL")).unwrap().unwrap();
    assert_eq!(recalled.symbol, "AAPL");
    assert_eq!(recalled.customer, "");
    assert_eq!(recalled.order_type, "2");
}

#[test]
fn order_templates_persist_and_round_trip_json() {
    use crate::model::templates::{OrderTemplate, export_templates_json, import_templates_json};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("templates.db");
    let store = Store::open(&path).unwrap();

    let mut values = OrderValues {
        symbol: "ESZ6".into(),
        side: "2".into(),
        order_type: "4".into(),
        quantity: "50".into(),
        price: "5900.25".into(),
        stop_price: "5899.50".into(),
        time_in_force: "3".into(),
        customer: "DESK-A".into(),
        ..OrderValues::default()
    };
    values.optional.insert(1, "ACC-01".into());
    values.optional.insert(110, "10".into());

    let tpl = OrderTemplate {
        id: None,
        name: "ESZ6 Stop-Limit IOC".into(),
        values: values.clone(),
        additional: "18=6".into(),
    };
    let tpl_id = store.save_order_template(&tpl).unwrap();
    let listed = store.order_templates().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].values, values);
    assert_eq!(listed[0].additional, "18=6");

    let json = export_templates_json(&listed);
    let parsed = import_templates_json(&json).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, tpl.name);
    assert_eq!(parsed[0].values, values);
    assert_eq!(parsed[0].additional, "18=6");

    store.delete_order_template(tpl_id).unwrap();
    assert_eq!(store.order_templates().unwrap().len(), 0);
}

#[test]
fn layouts_and_automation_presets_persist_across_reopen() {
    use crate::model::dock::DockLayout;
    use crate::model::execution::automation::{Response, Rule, Settings};
    use crate::model::templates::{ThemeId, WorkspaceLayout};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workstation.db");
    let mut store = Store::open(&path).unwrap();
    let profile_id = store.save_profile(None, &profile(1)).unwrap();

    let layout = WorkspaceLayout {
        name: "QA Split".into(),
        theme: ThemeId::Light,
        dock: DockLayout::with_bottom_inspector(),
        categories: Categories::ALL,
        visible_optional_tags: vec![1, 110, 167],
        ..WorkspaceLayout::default()
    };
    store.save_workspace_layout(&layout).unwrap();
    store.save_active_layout(&layout).unwrap();

    let settings = Settings {
        enabled: true,
        rules: [
            Rule {
                response: Response::PartialFill,
                quantity: "10".into(),
                price: "180.25".into(),
                text: String::new(),
            },
            Rule::default(),
            Rule::default(),
        ],
    };
    store
        .save_profile_automation(profile_id, &settings)
        .unwrap();
    store
        .save_automation_preset("Partial 10", &settings)
        .unwrap();

    drop(store);
    let reopened = Store::open(&path).unwrap();
    let active = reopened.load_active_layout().unwrap();
    assert_eq!(active.theme, ThemeId::Light);
    assert_eq!(active.dock, DockLayout::with_bottom_inspector());
    assert_eq!(active.categories, Categories::ALL);
    assert_eq!(active.visible_optional_tags, vec![1, 110, 167]);
    assert_eq!(reopened.workspace_layouts().unwrap().len(), 1);
    assert_eq!(
        reopened.load_profile_automation().unwrap().get(&profile_id),
        Some(&settings)
    );
    assert_eq!(reopened.automation_presets().unwrap().len(), 1);
}

#[test]
fn set_sequences_normalizes_zero_clear_history_and_auto_match_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session-mgmt.db");
    let mut store = Store::open(&path).unwrap();
    let first = store.save_profile(None, &profile(1)).unwrap();
    let second = store.save_profile(None, &profile(2)).unwrap();

    // Arm a reset, then override with custom sequences — reset flag must clear.
    store.arm_reset(first).unwrap();
    let seq = store.set_sequences(first, 42, 17).unwrap();
    assert_eq!(
        seq,
        SequenceNumbers {
            next_sender: 42,
            next_target: 17,
        }
    );
    let cp = store.checkpoint(first).unwrap();
    assert_eq!(cp.seq, seq);
    assert_eq!(cp.reset, Reset::None);

    // Entering 0 resets to the start of a FIX session (next MsgSeqNum = 1).
    let reset_zero = store.set_sequences(first, 0, 0).unwrap();
    assert_eq!(reset_zero, SequenceNumbers::default());
    assert_eq!(
        store.reset_sequences_local(first).unwrap(),
        SequenceNumbers::default()
    );
    assert!(store.set_sequences(first, SEQ_MAX + 1, 1).is_err());

    // Clear history removes only the target profile's unpinned rows and updates quota.
    append(&mut store, first, now(), b"first-1", 2).unwrap();
    append(&mut store, first, now(), b"first-2", 3).unwrap();
    append(&mut store, second, now(), b"second-1", 2).unwrap();
    let before_bytes = history_bytes(&store.connection).unwrap();
    assert_eq!(stored_bytes(&store, first).len(), 2);
    assert_eq!(stored_bytes(&store, second).len(), 1);
    assert_eq!(store.clear_history(first).unwrap(), 2);
    assert_eq!(stored_bytes(&store, first).len(), 0);
    assert_eq!(stored_bytes(&store, second), [b"second-1"]);
    assert!(history_bytes(&store.connection).unwrap() < before_bytes);
    // Sequence checkpoints stay intact after clear_history.
    assert_eq!(store.checkpoint(first).unwrap().seq.next_sender, 3);

    // Auto-match preference persists across reopen.
    store.save_profile_auto_match(first, true).unwrap();
    store.save_profile_auto_match(second, false).unwrap();
    drop(store);
    let reopened = Store::open(&path).unwrap();
    let loaded = reopened.load_profile_auto_match().unwrap();
    assert_eq!(loaded.get(&first), Some(&true));
    assert_eq!(loaded.get(&second), Some(&false));
}

#[test]
fn execution_defaults_persist_per_profile_across_reopen() {
    use crate::model::execution::{Action, ExecutionActionDefaults, ExecutionDefaults};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exec-defaults.db");
    let mut store = Store::open(&path).unwrap();
    let first = store.save_profile(None, &profile(1)).unwrap();
    let second = store.save_profile(None, &profile(2)).unwrap();

    let mut defaults = ExecutionDefaults::default();
    defaults.actions.insert(
        Action::PartialFill.key().into(),
        ExecutionActionDefaults {
            last_qty: "25".into(),
            last_px: "149.80".into(),
            text: "Part fill note".into(),
            additional: "30=XNAS".into(),
            ..ExecutionActionDefaults::default()
        },
    );
    defaults
        .symbol_prices
        .insert("AAPL".into(), "149.80".into());
    defaults.last_price = "149.80".into();
    store.save_execution_defaults(first, &defaults).unwrap();
    drop(store);

    let reopened = Store::open(&path).unwrap();
    let loaded_first = reopened.load_execution_defaults(first).unwrap();
    assert_eq!(loaded_first, defaults);
    assert_eq!(
        reopened.load_execution_defaults(second).unwrap(),
        ExecutionDefaults::default()
    );
    let all = reopened.load_all_execution_defaults().unwrap();
    assert_eq!(all.get(&first), Some(&defaults));
}

#[test]
fn order_draft_persists_handl_inst_additional_and_keep_open_across_reopen() {
    use crate::model::templates::LastOrderDraft;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("order-draft.db");
    let mut store = Store::open(&path).unwrap();
    let first = store.save_profile(None, &profile(1)).unwrap();
    let second = store.save_profile(None, &profile(2)).unwrap();

    let mut draft = LastOrderDraft {
        symbol: "NVDA".into(),
        side: "2".into(),
        order_type: "2".into(),
        quantity: "250".into(),
        price: "135.75".into(),
        time_in_force: "0".into(),
        customer: "DESK-CARE".into(),
        additional: "58=Care order;9001=Desk".into(),
        template_name: "NVDA Care".into(),
        keep_open: true,
        ..LastOrderDraft::default()
    };
    draft.optional.insert(21, "3".into());
    draft.optional.insert(1, "ACC-07".into());
    store.save_order_draft(first, &draft).unwrap();
    drop(store);

    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.load_order_draft(first).unwrap(), Some(draft));
    assert_eq!(reopened.load_order_draft(second).unwrap(), None);
}

/// Stores one message of `kind` with `fields` and returns its history row id.
fn message(
    store: &Store,
    id: i64,
    kind: &str,
    direction: Direction,
    status: &str,
    fields: &[(u32, &str)],
) -> i64 {
    let mut encoder = fix_codec::Encoder::new(1024);
    let mut body = encoder.start(kind.as_bytes());
    body.field_u64(34, 1);
    for (tag, value) in fields {
        body.field(*tag, value.as_bytes());
    }
    let raw = body.finish(b"FIX.4.4").unwrap().to_vec();
    let tx = store.write_transaction().unwrap();
    let packet = Packet {
        raw: &raw,
        direction,
        status,
    };
    let row = insert(&tx, id, Version::Fix44.into(), now(), &packet).unwrap();
    tx.commit().unwrap();
    row
}

fn row_ids(rows: &[Entry]) -> Vec<i64> {
    rows.iter().map(|row| row.id).collect()
}

fn categories_of(mask: u8) -> Categories {
    Category::ALL
        .into_iter()
        .enumerate()
        .fold(Categories::parse(""), |set, (at, category)| {
            set.with(category, mask & (1 << at) != 0)
        })
}

#[test]
fn each_message_type_is_in_one_category_and_the_query_matches_each_category_set() {
    use Category::{Admin, Application, Heartbeat};
    let cases = [
        ("A", Admin),
        ("5", Admin),
        ("1", Admin),
        ("2", Admin),
        ("3", Admin),
        ("4", Admin),
        ("0", Heartbeat),
        ("D", Application),
        ("8", Application),
    ];
    for (kind, category) in cases {
        assert_eq!(Category::of(kind), category, "35={kind}");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("categories.db")).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let mut rows = Vec::new();
    for (kind, category) in cases {
        let row = message(&store, id, kind, Direction::Received, "Received", &[]);
        rows.push((row, category, kind == "3"));
    }
    let fields = [(39, "8"), (150, "8")];
    let rejected = message(&store, id, "8", Direction::Received, "Received", &fields);
    rows.push((rejected, Application, true));
    for mask in 0..8 {
        let categories = categories_of(mask);
        for errors_only in [false, true] {
            let filter = Filter {
                categories,
                errors_only,
                ..Filter::default()
            };
            let expected: Vec<i64> = rows
                .iter()
                .rev()
                .filter(|(_, category, error)| {
                    categories.contains(*category) && (!errors_only || *error)
                })
                .map(|(row, _, _)| *row)
                .collect();
            let got = row_ids(&store.history(id, &filter, None).unwrap());
            assert_eq!(
                got,
                expected,
                "{} errors={errors_only}",
                categories.encode()
            );
        }
    }
}

/// The rows that `filter` keeps, written without SQL.
fn keeps(filter: &Filter, row: &Entry) -> bool {
    let raw = String::from_utf8_lossy(&row.raw).to_lowercase();
    let text = filter.text.to_lowercase();
    let error = matches!(row.kind.as_str(), "3" | "j" | "9")
        || !matches!(row.status.as_str(), "Sent" | "Received")
        || (row.kind == "8" && (raw.contains("\x0139=8\x01") || raw.contains("\x01150=8\x01")));
    filter.direction.is_none_or(|dir| dir == row.direction)
        && (text.is_empty()
            || raw.contains(&text)
            || row.summary.to_lowercase().contains(&text)
            || row.status.to_lowercase().contains(&text))
        && filter.categories.contains(Category::of(&row.kind))
        && (!filter.errors_only || error)
        && filter
            .chain
            .as_ref()
            .is_none_or(|ids| ids.contains(&row.id))
}

/// `count` stored messages of mixed types, directions, statuses, orders, and symbols.
fn mixed_history(store: &Store, id: i64, count: usize) -> Vec<Entry> {
    const KINDS: [&str; 11] = ["0", "A", "5", "1", "2", "3", "4", "D", "8", "j", "F"];
    (0..count)
        .map(|i| {
            let direction = if i % 3 == 0 {
                Direction::Sent
            } else {
                Direction::Received
            };
            let status = match (i % 13, direction) {
                (0, _) => "Write failed",
                (5, _) => "Automation skipped",
                (_, Direction::Sent) => "Sent",
                (_, Direction::Received) => "Received",
            };
            let order = format!("ORD-{}", i % 17);
            let fields = [
                (11, order.as_str()),
                (55, ["AAPL", "MSFT", "IBM"][i % 3]),
                (39, if i % 19 == 0 { "8" } else { "0" }),
            ];
            let kind = KINDS[i * 7 % KINDS.len()];
            let row = message(store, id, kind, direction, status, &fields);
            store.entry_by_id(id, row).unwrap().unwrap()
        })
        .collect()
}

#[test]
fn paged_history_equals_the_filtered_full_history() {
    use proptest::prelude::*;
    const COUNT: usize = PAGE_ROWS as usize * 2 + 50;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("paged.db")).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let rows = mixed_history(&store, id, COUNT);
    let directions = [None, Some(Direction::Sent), Some(Direction::Received)];
    let texts = vec!["", "aapl", "ORD-3", "zzz", "failed"];
    let strategy = (
        0..3usize,
        0..8u8,
        any::<bool>(),
        prop::sample::select(texts),
        prop::option::of(prop::collection::vec(0..COUNT, 0..30)),
    );
    let config = proptest::test_runner::Config {
        cases: 48,
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    };
    let mut runner = proptest::test_runner::TestRunner::new(config);
    runner
        .run(&strategy, |(dir, mask, errors_only, text, chain)| {
            let filter = Filter {
                direction: directions[dir],
                text: text.into(),
                categories: categories_of(mask),
                errors_only,
                chain: chain.map(|at| at.into_iter().map(|i| rows[i].id).collect()),
            };
            let mut paged = Vec::new();
            let mut before = None;
            loop {
                let page = store.history(id, &filter, before).unwrap();
                paged.extend(row_ids(&page));
                before = page.last().map(|row| row.id);
                if page.len() < PAGE_ROWS as usize {
                    break;
                }
            }
            let expected: Vec<i64> = rows
                .iter()
                .rev()
                .filter(|row| keeps(&filter, row))
                .map(|row| row.id)
                .collect();
            prop_assert_eq!(paged, expected, "{:?}", filter);
            Ok(())
        })
        .unwrap();
}

#[test]
fn chain_filter_runs_in_the_query_so_page_one_count_and_export_hold_the_whole_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("chain.db")).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    let total = PAGE_ROWS as usize * 2 + 60;
    let mut chain = Vec::new();
    for i in 0..total {
        let member = i == 0 || i == total / 2 || i == total - 1;
        let (kind, order) = if member {
            ("8", "CHAIN-1")
        } else {
            ("D", "OTHER")
        };
        let row = message(
            &store,
            id,
            kind,
            Direction::Received,
            "Received",
            &[(11, order)],
        );
        if member {
            chain.push(row);
        }
    }
    let unfiltered = store.history(id, &Filter::default(), None).unwrap();
    assert!(!unfiltered.iter().any(|row| row.id == chain[0]));
    let filter = Filter {
        chain: Some(chain.clone()),
        ..Filter::default()
    };
    let page = store.history(id, &filter, None).unwrap();
    chain.reverse();
    assert_eq!(row_ids(&page), chain);
    assert_eq!(store.export_bytes(id, &filter).unwrap().0, 3);
    let empty = Filter {
        chain: Some(Vec::new()),
        ..Filter::default()
    };
    assert!(store.history(id, &empty, None).unwrap().is_empty());
    assert_eq!(store.export_bytes(id, &empty).unwrap().0, 0);
}

#[test]
fn a_session_dictionary_is_saved_replaced_and_removed_with_its_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dictionary.db");
    let count = |store: &Store| -> i64 {
        store
            .connection
            .query_row("SELECT COUNT(*) FROM profile_dictionary", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    let mut store = Store::open(&path).unwrap();
    let mut custom = profile(1);
    custom.dictionary = Some(crate::dialect::tests::venue());
    let id = store.save_profile(None, &custom).unwrap();
    let plain = store.save_profile(None, &profile(2)).unwrap();
    drop(store);

    let mut store = Store::open(&path).unwrap();
    let read = |store: &Store, id| {
        let saved = store.profiles().unwrap().into_iter().find(|p| p.id == id);
        saved.unwrap().profile
    };
    let saved = read(&store, id).dictionary.unwrap();
    assert_eq!(saved.name(), "venue.xml");
    assert_eq!(saved.xml(), crate::dialect::tests::VENUE);
    assert!(read(&store, plain).dictionary.is_none());

    custom.dictionary = None;
    store.save_profile(Some(id), &custom).unwrap();
    assert!(read(&store, id).dictionary.is_none());
    assert_eq!(count(&store), 0);

    custom.dictionary = Some(saved);
    store.save_profile(Some(id), &custom).unwrap();
    assert_eq!(count(&store), 1);
    store.delete_profile(id).unwrap();
    assert_eq!(count(&store), 0);
}

#[test]
fn v3_database_gets_the_dictionary_table_and_keeps_its_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v3.db");
    let mut store = Store::open(&path).unwrap();
    let id = store.save_profile(None, &profile(1)).unwrap();
    drop(store);
    let old = Connection::open(&path).unwrap();
    old.execute_batch("DROP TABLE profile_dictionary; PRAGMA user_version=3;")
        .unwrap();
    drop(old);

    let store = Store::open(&path).unwrap();
    assert_eq!(schema_version(&store.connection).unwrap(), SCHEMA_VERSION);
    let saved = store.profiles().unwrap();
    assert_eq!((saved.len(), saved[0].id), (1, id));
    assert!(saved[0].profile.dictionary.is_none());
}
