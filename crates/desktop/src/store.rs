mod benchmarks;
mod templates;

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fix_codec::{UtcMillis, tag};
use fix_dict::Version;
use fix_session::{Role, SequenceNumbers};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, ffi, params};

use crate::dialect::{Dialect, SessionDictionary};
use crate::model::templates::{decode_optional_tags, encode_optional_tags};
use crate::model::{OrderValues, Profile, now};
use crate::{Result, invalid, logging};

const RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const PAGE_ROWS: u32 = 200;
pub const SEQ_MAX: u64 = (i64::MAX - 1) as u64;
const PROFILES_MAX: i64 = 128;
const SCHEMA: &str = include_str!("schema.sql");
const QUOTA_SCHEMA: &str = include_str!("store/history-quota.sql");
const SCHEMA_VERSION: u32 = 4;
const CUSTOMER_SCHEMA: &str = "
ALTER TABLE order_values ADD COLUMN customer TEXT NOT NULL DEFAULT '';
PRAGMA user_version=2;
";
const WORKSTATION_SCHEMA: &str = "
ALTER TABLE order_values ADD COLUMN order_type TEXT NOT NULL DEFAULT '2';
ALTER TABLE order_values ADD COLUMN stop_price TEXT NOT NULL DEFAULT '';
ALTER TABLE order_values ADD COLUMN time_in_force TEXT NOT NULL DEFAULT '';
ALTER TABLE order_values ADD COLUMN expire_date TEXT NOT NULL DEFAULT '';
ALTER TABLE order_values ADD COLUMN optional_tags TEXT NOT NULL DEFAULT '';
CREATE TABLE IF NOT EXISTS workstation_store (
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY(kind, name)
) WITHOUT ROWID;
PRAGMA user_version=3;
";
/// `orders` is 1 when the order messages keep their standard meaning.
const DICTIONARY_SCHEMA: &str = "
CREATE TABLE profile_dictionary (
    profile INTEGER PRIMARY KEY REFERENCES profile(id),
    name TEXT NOT NULL,
    digest TEXT NOT NULL,
    orders INTEGER NOT NULL,
    xml TEXT NOT NULL
);
PRAGMA user_version=4;
";
const TRIM_ROWS: usize = 256;
const MIGRATION_TRIM_ROWS: usize = 8;
const MIB: usize = 1024 * 1024;
/// The most raw bytes that one evidence read returns.
pub(crate) const EVIDENCE_BYTES: usize = 6 * MIB;

#[derive(Debug, Clone, Copy)]
struct HistoryLimits {
    soft: usize,
    hard: usize,
    wal_pressure: u64,
    max_pages: u32,
}

const LIMITS: HistoryLimits = HistoryLimits {
    soft: 128 * MIB,
    hard: 256 * MIB,
    wal_pressure: 16 * MIB as u64,
    max_pages: 131_072,
};

#[derive(Debug)]
pub struct Store {
    pub lab: crate::counterparty::Lab,
    connection: Connection,
    database: PathBuf,
    wal: PathBuf,
    limits: HistoryLimits,
    pins: Arc<Mutex<BTreeMap<i64, usize>>>,
}

#[derive(Debug)]
pub(crate) struct PendingWrites {
    ids: Vec<i64>,
    pins: Arc<Mutex<BTreeMap<i64, usize>>>,
}

impl PendingWrites {
    pub(crate) fn ids(&self) -> &[i64] {
        &self.ids
    }
}

impl Drop for PendingWrites {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            let mut pins = self
                .pins
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in &self.ids {
                if let std::collections::btree_map::Entry::Occupied(mut pin) = pins.entry(*id) {
                    if *pin.get() == 1 {
                        pin.remove();
                    } else {
                        *pin.get_mut() -= 1;
                    }
                }
            }
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct LoopbackPair {
    pub initiator_id: i64,
    pub acceptor_id: i64,
}

#[derive(Debug, Clone)]
pub struct SavedProfile {
    pub id: i64,
    pub profile: Profile,
}

#[derive(Debug, Clone, Copy)]
pub struct Checkpoint {
    pub seq: SequenceNumbers,
    pub reset: Reset,
}

/// The state of an operator sequence reset. The `reset` column stores it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Reset {
    #[default]
    None,
    /// The operator confirmed a reset to 1. The next Logon in each direction
    /// must have ResetSeqNumFlag=Y and MsgSeqNum=1.
    Armed,
    /// The initiator reserved its reset Logon, but no valid reply arrived.
    /// A missing reply does not show whether the peer applied the reset, so
    /// the operator must check the peer before the next connection.
    Unconfirmed,
}

impl rusqlite::ToSql for Reset {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        let stored: i64 = match self {
            Self::None => 0,
            Self::Armed => 1,
            Self::Unconfirmed => 2,
        };
        Ok(stored.into())
    }
}

impl rusqlite::types::FromSql for Reset {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        match i64::column_result(value)? {
            0 => Ok(Self::None),
            1 => Ok(Self::Armed),
            2 => Ok(Self::Unconfirmed),
            other => Err(rusqlite::types::FromSqlError::OutOfRange(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Received,
    Sent,
}

/// The kind of a stored message. Each message type is in exactly one category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// Every type that is not a session-level message, also an unknown or missing type.
    Application,
    /// Logon, Logout, TestRequest, ResendRequest, Reject, and SequenceReset.
    Admin,
    /// Heartbeat (35=0).
    Heartbeat,
}

impl Category {
    pub const ALL: [Self; 3] = [Self::Application, Self::Admin, Self::Heartbeat];

    pub fn of(kind: &str) -> Self {
        match kind.as_bytes() {
            tag::msg_type::HEARTBEAT => Self::Heartbeat,
            other if tag::msg_type::is_admin(other) => Self::Admin,
            _ => Self::Application,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Application => "Application",
            Self::Admin => "Admin",
            Self::Heartbeat => "Heartbeat",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Application => "application",
            Self::Admin => "admin",
            Self::Heartbeat => "heartbeat",
        }
    }

    /// The bit of this category in [`Categories`]; `WHERE_HISTORY` uses the same bits.
    const fn bit(self) -> u8 {
        match self {
            Self::Application => 1,
            Self::Admin => 2,
            Self::Heartbeat => 4,
        }
    }
}

/// A set of message categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Categories(u8);

impl Categories {
    pub const ALL: Self = Self(7);
    /// The timeline default: Heartbeats hidden.
    pub const VIEW: Self = Self(3);

    pub const fn contains(self, category: Category) -> bool {
        self.0 & category.bit() != 0
    }

    #[must_use]
    pub const fn with(self, category: Category, on: bool) -> Self {
        if on {
            Self(self.0 | category.bit())
        } else {
            Self(self.0 & !category.bit())
        }
    }

    /// Comma-separated keys, such as `application,admin`.
    pub fn encode(self) -> String {
        Category::ALL
            .into_iter()
            .filter(|category| self.contains(*category))
            .map(Category::key)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Reads [`Categories::encode`]; unknown keys are ignored.
    pub fn parse(text: &str) -> Self {
        text.split(',').fold(Self(0), |set, key| {
            Category::ALL
                .into_iter()
                .find(|category| category.key() == key.trim())
                .map_or(set, |category| set.with(category, true))
        })
    }
}

/// The rows that a history query returns. The default returns every row.
#[derive(Debug, Clone)]
pub struct Filter {
    pub direction: Option<Direction>,
    pub text: String,
    pub categories: Categories,
    /// Rejects, failed writes, bad frames, and automation skips, in any category.
    pub errors_only: bool,
    /// When set, only these history rows: the messages of one order chain.
    pub chain: Option<Vec<i64>>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            direction: None,
            text: String::new(),
            categories: Categories::ALL,
            errors_only: false,
            chain: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: i64,
    pub time: UtcMillis,
    pub direction: Direction,
    pub kind: String,
    pub seq: String,
    pub summary: String,
    pub status: String,
    pub transferred: usize,
    pub raw: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct Packet<'a> {
    pub raw: &'a [u8],
    pub direction: Direction,
    pub status: &'a str,
}

pub(crate) struct Transition<'a> {
    pub dialect: Dialect,
    pub time: UtcMillis,
    pub checkpoint: Checkpoint,
    pub received: Option<Packet<'a>>,
    pub outgoing: &'a [&'a [u8]],
    pub values: Option<&'a OrderValues>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_limits(path, LIMITS)
    }

    fn open_with_limits(path: &Path, limits: HistoryLimits) -> Result<Self> {
        Self::connect(path, limits, Arc::default())
    }

    /// Create another connection for the same locked app instance.
    pub fn connector(&self) -> impl FnOnce() -> Result<Self> + Send + 'static + use<> {
        let path = self.database.clone();
        let limits = self.limits;
        let pins = Arc::clone(&self.pins);
        let lab = self.lab.clone();
        move || {
            let mut s = Self::connect(&path, limits, pins)?;
            s.lab = lab;
            Ok(s)
        }
    }

    fn connect(
        path: &Path,
        limits: HistoryLimits,
        pins: Arc<Mutex<BTreeMap<i64, usize>>>,
    ) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch(
            "PRAGMA page_size=4096;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             PRAGMA wal_autocheckpoint=128;
             PRAGMA journal_size_limit=4194304;
             PRAGMA cache_spill=OFF;",
        )?;
        let page_size: u32 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        if page_size != 4096 {
            return Err(invalid(
                "The FIXTester database requires 4096-byte SQLite pages.",
            ));
        }

        connection.pragma_update(None, "max_page_count", limits.max_pages)?;
        let database = std::fs::canonicalize(path)?;
        let mut wal = database.as_os_str().to_os_string();
        wal.push("-wal");
        let store = Self {
            lab: crate::counterparty::Lab::default(),
            connection,
            database,
            wal: PathBuf::from(wal),
            limits,
            pins,
        };
        tracing::debug!(target: logging::STORAGE, "Opened {}", store.database.display());
        store.migrate()?;
        if history_bytes(&store.connection)? > limits.hard {
            tracing::debug!(target: logging::STORAGE, "The history is above its limit; removing the oldest messages");
            store.trim_to(limits.soft)?;
        }
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let found = schema_version(&self.connection)?;
        while schema_version(&self.connection)? != SCHEMA_VERSION {
            let tx = self.write_transaction()?;
            match schema_version(&tx)? {
                0 => {
                    let result = tx
                        .execute_batch(SCHEMA)
                        .and_then(|()| tx.execute_batch(QUOTA_SCHEMA));
                    match result {
                        Ok(()) => tx.commit()?,
                        Err(error)
                            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) =>
                        {
                            // SQLITE_FULL can roll back the transaction itself.
                            drop(tx);
                            if !self.reclaim_legacy_pages()? {
                                return Err(error.into());
                            }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                1 => {
                    tx.execute_batch(CUSTOMER_SCHEMA)?;
                    tx.commit()?;
                }
                2 => {
                    tx.execute_batch(WORKSTATION_SCHEMA)?;
                    tx.commit()?;
                }
                3 => {
                    tx.execute_batch(DICTIONARY_SCHEMA)?;
                    tx.commit()?;
                }
                SCHEMA_VERSION => return Ok(()),
                _ => return Err(invalid("This FIXTester database uses a newer schema.")),
            }
        }
        if (1..SCHEMA_VERSION).contains(&found) {
            tracing::info!(target: logging::STORAGE, "Database updated from schema {found} to {SCHEMA_VERSION}");
        }
        Ok(())
    }

    fn reclaim_legacy_pages(&self) -> Result<bool> {
        let tx = self.write_transaction()?;
        if schema_version(&tx)? != 0 {
            return Ok(true);
        }
        // The next migration attempt can reuse reclaimed pages. A crash can
        // leave this batch committed with schema version 0, which is safe to retry.
        let removed = tx.execute(
            "DELETE FROM history WHERE id IN (SELECT id FROM history ORDER BY id LIMIT ?1)",
            [MIGRATION_TRIM_ROWS],
        )?;
        tx.commit()?;
        Ok(removed != 0)
    }

    fn wal_len(&self) -> Result<u64> {
        match std::fs::metadata(&self.wal) {
            Ok(metadata) => Ok(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(database_fault(
                ffi::SQLITE_IOERR,
                &format!("Cannot inspect WAL {}: {error}", self.wal.display()),
            )),
        }
    }

    fn write_transaction(&self) -> Result<Transaction<'_>> {
        for _ in 0..2 {
            if self.wal_len()? >= self.limits.wal_pressure {
                self.connection
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            }
            let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
            if self.wal_len()? < self.limits.wal_pressure {
                return Ok(tx);
            }
            // Another writer can cross the gate before BEGIN gets the lock.
            // Release the lock before trying a truncate checkpoint again.
            tx.rollback()?;
        }
        Err(storage_pressure(
            "The SQLite WAL remains above the write threshold after checkpoint.",
        ))
    }

    fn pinned_ids(&self) -> String {
        let ids = self
            .pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        format!(
            "[{}]",
            ids.keys().map(i64::to_string).collect::<Vec<_>>().join(",")
        )
    }

    fn protect(&self, ids: Vec<i64>) -> PendingWrites {
        if !ids.is_empty() {
            let mut pins = self
                .pins
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in &ids {
                *pins.entry(*id).or_default() += 1;
            }
        }
        PendingWrites {
            ids,
            pins: Arc::clone(&self.pins),
        }
    }

    pub fn profiles(&self) -> Result<Vec<SavedProfile>> {
        let mut query = self.connection.prepare(
            "SELECT p.id,p.name,p.version,p.sender,p.target,p.role,p.address,p.heartbeat,
                    d.name,d.digest
             FROM profile p LEFT JOIN profile_dictionary d ON d.profile=p.id
             ORDER BY p.name,p.id",
        )?;
        let rows = query.query_map([], |row| {
            let dictionary: Option<String> = row.get(8)?;
            let digest: Option<String> = row.get(9)?;
            Ok((read_profile(row)?, dictionary.zip(digest)))
        })?;
        rows.map(|row| {
            let (mut saved, dictionary) = row?;
            if let Some((name, digest)) = dictionary {
                let xml = || {
                    Ok(self.connection.query_row(
                        "SELECT xml FROM profile_dictionary WHERE profile=?1",
                        [saved.id],
                        |row| row.get(0),
                    )?)
                };
                let version = saved.profile.version;
                saved.profile.dictionary =
                    Some(SessionDictionary::stored(version, name, digest, xml)?);
            }
            Ok(saved)
        })
        .collect()
    }

    pub fn save_profile(&mut self, id: Option<i64>, profile: &Profile) -> Result<i64> {
        if let Some(id) = id {
            self.lab.available(id)?;
        }
        let tx = self.write_transaction()?;
        let id = Self::save_profile_in(&tx, id, profile)?;
        tx.commit()?;
        tracing::info!(target: logging::SESSION, "Session {id} saved ({:?}, {})", profile.role, profile.address);
        Ok(id)
    }

    pub fn create_loopback_pair(&self) -> Result<LoopbackPair> {
        let tx = self.write_transaction()?;
        let profiles = self.profiles()?;
        for _ in 0..16 {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let address = listener.local_addr()?;
            let port = address.port();
            if profiles.iter().any(|p| p.profile.address.port() == port) {
                continue;
            }
            let client = Profile {
                name: format!("Loopback Client {port}"),
                version: Version::Fix44,
                sender: format!("CLIENT_{port}"),
                target: format!("BROKER_{port}"),
                role: Role::Initiator,
                address,
                heartbeat: 30,
                dictionary: None,
            };
            let broker = Profile {
                name: format!("Loopback Broker {port}"),
                sender: client.target.clone(),
                target: client.sender.clone(),
                role: Role::Acceptor,
                ..client.clone()
            };
            let pair = LoopbackPair {
                initiator_id: Self::save_profile_in(&tx, None, &client)?,
                acceptor_id: Self::save_profile_in(&tx, None, &broker)?,
            };
            tx.commit()?;
            tracing::info!(target: logging::SESSION, "Loopback sessions {} and {} saved ({address})", pair.initiator_id, pair.acceptor_id);
            return Ok(pair);
        }
        Err(invalid(
            "Could not find an unused loopback port. Try again.",
        ))
    }

    fn save_profile_in(tx: &Transaction<'_>, id: Option<i64>, profile: &Profile) -> Result<i64> {
        profile.validate()?;
        let role = i64::from(profile.role == Role::Acceptor);
        let address = profile.address.to_string();
        if let Some(id) = id {
            let changed = tx.execute(
                "UPDATE profile SET name=?1,role=?2,address=?3,heartbeat=?4
                 WHERE id=?5 AND version=?6 AND sender=?7 AND target=?8",
                params![
                    profile.name,
                    role,
                    address,
                    profile.heartbeat,
                    id,
                    profile.version.begin_string(),
                    profile.sender,
                    profile.target
                ],
            )?;
            if changed != 1 {
                return Err(invalid(
                    "The FIX version and CompIDs of a saved profile are fixed.",
                ));
            }
            save_dictionary(tx, id, profile.dictionary.as_ref())?;
            return Ok(id);
        }
        let count: i64 = tx.query_row("SELECT count(*) FROM profile", [], |row| row.get(0))?;
        if count >= PROFILES_MAX {
            return Err(invalid("The database can hold at most 128 profiles."));
        }
        let added = tx.execute(
            "INSERT INTO profile(id,name,version,sender,target,role,address,heartbeat)
             VALUES(max(coalesce((SELECT max(id) FROM profile),0),
                        coalesce((SELECT CAST(payload AS INTEGER) FROM workstation_store
                                  WHERE kind='profile_ids' AND name='deleted'),0))+1,?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(version,sender,target) DO NOTHING",
            params![
                profile.name,
                profile.version.begin_string(),
                profile.sender,
                profile.target,
                role,
                address,
                profile.heartbeat
            ],
        )?;
        if added != 1 {
            return Err(invalid(
                "A profile already uses this FIX version and CompID pair.",
            ));
        }
        let id = tx.last_insert_rowid();
        save_dictionary(tx, id, profile.dictionary.as_ref())?;
        Ok(id)
    }

    pub fn checkpoint(&self, id: i64) -> Result<Checkpoint> {
        Ok(self.connection.query_row(
            "SELECT next_send,next_receive,reset FROM profile WHERE id=?1",
            [id],
            |row| {
                Ok(Checkpoint {
                    seq: SequenceNumbers {
                        next_sender: row.get(0)?,
                        next_target: row.get(1)?,
                    },
                    reset: row.get(2)?,
                })
            },
        )?)
    }

    pub(crate) fn arm_reset(&self, id: i64) -> Result<()> {
        self.lab.available(id)?;
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE profile SET next_send=1,next_receive=1,reset=?1 WHERE id=?2",
            params![Reset::Armed, id],
        )?;
        if updated != 1 {
            return Err(invalid("Select a saved profile."));
        }
        tx.commit()?;
        Ok(())
    }

    /// Records the operator decision that the peer applied an unconfirmed
    /// reset. The session keeps the reserved sequence numbers.
    pub(crate) fn keep_reset_numbers(&self, id: i64) -> Result<()> {
        self.lab.available(id)?;
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE profile SET reset=?1 WHERE id=?2 AND reset=?3",
            params![Reset::None, id, Reset::Unconfirmed],
        )?;
        if updated != 1 {
            return Err(invalid("No unconfirmed reset is waiting for this profile."));
        }
        tx.commit()?;
        Ok(())
    }

    /// Sets the next outbound and inbound sequence numbers locally and clears
    /// any armed/unconfirmed reset flag. A value of `0` resets to the start of
    /// a session (next MsgSeqNum = 1).
    pub fn set_sequences(&self, id: i64, outbound: u64, inbound: u64) -> Result<SequenceNumbers> {
        self.lab.available(id)?;
        let seq = SequenceNumbers {
            next_sender: normalize_sequence(outbound)?,
            next_target: normalize_sequence(inbound)?,
        };
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE profile SET next_send=?1,next_receive=?2,reset=?3 WHERE id=?4",
            params![seq.next_sender, seq.next_target, Reset::None, id],
        )?;
        if updated != 1 {
            return Err(invalid("Select a saved profile."));
        }
        tx.commit()?;
        Ok(seq)
    }

    /// Resets outbound and inbound sequence numbers to 0 (next MsgSeqNum = 1)
    /// locally without requiring `ResetSeqNumFlag=Y`.
    pub fn reset_sequences_local(&self, id: i64) -> Result<SequenceNumbers> {
        self.set_sequences(id, 0, 0)
    }

    /// Clears any armed or unconfirmed reset state while keeping the stored
    /// sequence numbers intact.
    pub(crate) fn clear_reset_state(&self, id: i64) -> Result<()> {
        self.lab.available(id)?;
        let tx = self.write_transaction()?;
        let updated = tx.execute(
            "UPDATE profile SET reset=?1 WHERE id=?2",
            params![Reset::None, id],
        )?;
        if updated != 1 {
            return Err(invalid("Select a saved profile."));
        }
        tx.commit()?;
        Ok(())
    }

    /// Removes stored history rows for a profile while respecting in-flight
    /// write pins. Sequence checkpoints and profile settings are untouched.
    pub fn clear_history(&self, id: i64) -> Result<usize> {
        self.lab.available(id)?;
        let tx = self.write_transaction()?;
        let removed = tx.execute(
            "DELETE FROM history WHERE profile=?1
             AND id NOT IN (SELECT value FROM json_each(?2))",
            params![id, self.pinned_ids()],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn last_values(&self, id: i64, symbol: Option<&str>) -> Result<Option<OrderValues>> {
        Ok(self
            .connection
            .query_row(
                "SELECT symbol,side,order_type,quantity,price,stop_price,
                        time_in_force,expire_date,customer,optional_tags
                 FROM order_values WHERE profile=?1
                 AND (?2 IS NULL OR symbol=?2) ORDER BY recent DESC LIMIT 1",
                params![id, symbol],
                |row| {
                    let optional_raw: String = row.get(9)?;
                    Ok(OrderValues {
                        symbol: row.get(0)?,
                        side: row.get(1)?,
                        order_type: row.get(2)?,
                        quantity: row.get(3)?,
                        price: row.get(4)?,
                        stop_price: row.get(5)?,
                        time_in_force: row.get(6)?,
                        expire_date: row.get(7)?,
                        customer: row.get(8)?,
                        optional: decode_optional_tags(&optional_raw),
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn next_serial(&self) -> Result<u64> {
        let tx = self.write_transaction()?;
        let number: u64 = tx.query_row(
            "UPDATE serial SET value=value+1 RETURNING value",
            [],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(number)
    }

    pub(crate) fn next_order_id(&self, time: UtcMillis) -> Result<String> {
        let number = self.next_serial()?;
        Ok(format!("FT-{}-{number}", time.0))
    }

    pub(crate) fn commit(&mut self, id: i64, change: &Transition<'_>) -> Result<PendingWrites> {
        for _ in 0..4 {
            let tx = self.write_transaction()?;
            let before = history_bytes(&tx)?;
            let last_existing: i64 =
                tx.query_row("SELECT coalesce(max(id),0) FROM history", [], |row| {
                    row.get(0)
                })?;
            let outgoing = Self::record(&tx, id, change)?;
            let after = history_bytes(&tx)?;
            let added = after - before;
            let available = self.limits.hard.checked_sub(added).ok_or_else(|| {
                storage_pressure("One FIX session transition exceeds the history hard cap.")
            })?;
            if trim_oldest(
                &tx,
                after,
                self.limits.hard,
                last_existing,
                &self.pinned_ids(),
            )? <= self.limits.hard
            {
                // Publish the pins before SQLite releases the lock to another trimmer.
                let pending = self.protect(outgoing);
                tx.commit()?;
                return Ok(pending);
            }
            tx.rollback()?;
            self.trim_to(available)?;
        }
        Err(storage_pressure(
            "Concurrent FIX traffic exhausted the history quota.",
        ))
    }

    fn record(tx: &Transaction<'_>, id: i64, change: &Transition<'_>) -> Result<Vec<i64>> {
        let Checkpoint { seq, reset } = change.checkpoint;
        tx.execute(
            "UPDATE profile SET next_send=?1,next_receive=?2,reset=?3 WHERE id=?4",
            params![seq.next_sender, seq.next_target, reset, id],
        )?;
        if let Some(packet) = &change.received {
            insert(tx, id, change.dialect, change.time, packet)?;
        }
        let mut outgoing = Vec::with_capacity(change.outgoing.len());
        for raw in change.outgoing {
            outgoing.push(insert(
                tx,
                id,
                change.dialect,
                change.time,
                &Packet {
                    raw,
                    direction: Direction::Sent,
                    status: "Unconfirmed",
                },
            )?);
        }
        if let Some(values) = change.values {
            let recent = outgoing
                .first()
                .copied()
                .ok_or_else(|| invalid("Order frame missing."))?;
            remember(tx, id, recent, values)?;
        }
        Ok(outgoing)
    }

    pub(crate) fn finish_write(&self, id: i64, count: usize, complete: bool) -> Result<()> {
        let status = if complete { "Sent" } else { "Write failed" };
        let tx = self.write_transaction()?;
        let changed = tx.execute(
            "UPDATE history SET status=?1,transferred=?2
             WHERE id=?3 AND direction=1 AND status='Unconfirmed'",
            params![status, count, id],
        )?;
        if changed != 1 {
            return Err(database_fault(
                ffi::SQLITE_CORRUPT,
                &format!("Cannot record write result for history row {id}."),
            ));
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns true when retention and size maintenance have caught up.
    pub fn purge(&self) -> Result<bool> {
        let age_done = self.purge_before(retention_cutoff())?;
        let (_, remaining) = self.trim_batch(self.limits.soft)?;
        Ok(age_done && remaining <= self.limits.soft)
    }

    fn purge_before(&self, cutoff: u64) -> Result<bool> {
        let tx = self.write_transaction()?;
        let removed = tx.execute(
            "DELETE FROM history WHERE id IN (SELECT id FROM history
             WHERE time_ms<?1 AND id NOT IN (SELECT value FROM json_each(?2))
             ORDER BY time_ms LIMIT ?3)",
            params![cutoff, self.pinned_ids(), TRIM_ROWS],
        )?;
        tx.commit()?;
        Ok(removed < TRIM_ROWS)
    }

    fn trim_to(&self, target: usize) -> Result<()> {
        // Another writer can replenish history between batches. Bound the work in one call.
        let excess = history_bytes(&self.connection)?.saturating_sub(target);
        let batches = excess.div_ceil(144 * TRIM_ROWS) + 4;
        for _ in 0..batches {
            let (before, remaining) = self.trim_batch(target)?;
            if remaining <= target {
                return Ok(());
            }
            if remaining == before {
                return Err(storage_pressure(
                    "Pending FIX writes occupy the available history quota.",
                ));
            }
        }
        Err(storage_pressure(
            "History trim did not reach its target. Retry after traffic slows.",
        ))
    }

    fn trim_batch(&self, target: usize) -> Result<(usize, usize)> {
        let tx = self.write_transaction()?;
        let before = history_bytes(&tx)?;
        let remaining = trim_oldest(&tx, before, target, i64::MAX, &self.pinned_ids())?;
        tx.commit()?;
        Ok((before, remaining))
    }

    pub fn history(&self, id: i64, filter: &Filter, before: Option<i64>) -> Result<Vec<Entry>> {
        let mut query = self.connection.prepare(&format!(
            "SELECT id,time_ms,direction,kind,seq,summary,status,transferred,raw {WHERE_HISTORY}
             AND (?8 IS NULL OR id<?8) ORDER BY id DESC LIMIT {PAGE_ROWS}",
        ))?;
        let rows = query.query_map(
            params![
                id,
                direction_param(filter),
                filter.text,
                filter.categories.0,
                retention_cutoff(),
                chain_param(filter),
                filter.errors_only,
                before
            ],
            read_entry,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn evidence_rows(
        &self,
        profile: i64,
        focus: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Entry>> {
        // One read snapshot, independent of the displayed page and its filters.
        let mut stmt=self.connection.prepare(
            "SELECT id,time_ms,direction,kind,seq,summary,status,transferred,raw FROM history
             WHERE profile=?1 ORDER BY abs(id-coalesce(?2,(SELECT max(id) FROM history WHERE profile=?1))),id LIMIT ?3")?;
        let mut rows = Vec::new();
        let mut bytes = 0;
        for row in stmt.query_map(params![profile, focus, limit], read_entry)? {
            let row = row?;
            bytes += row.raw.len();
            if bytes > EVIDENCE_BYTES {
                break;
            }
            rows.push(row);
        }
        rows.sort_unstable_by_key(|e| e.id);
        Ok(rows)
    }

    pub fn entry_by_id(&self, profile_id: i64, entry_id: i64) -> Result<Option<Entry>> {
        Ok(self
            .connection
            .query_row(
                "SELECT id,time_ms,direction,kind,seq,summary,status,transferred,raw
                 FROM history WHERE profile=?1 AND id=?2",
                params![profile_id, entry_id],
                read_entry,
            )
            .optional()?)
    }

    pub fn export_bytes(&self, id: i64, filter: &Filter) -> Result<(usize, Vec<u8>)> {
        let (count, chunks) = self.capture_export(id, filter)?;
        let total: usize = chunks.iter().map(Vec::len).sum();
        let mut out = Vec::new();
        out.try_reserve_exact(total)
            .map_err(|err| invalid(format!("Cannot allocate export buffer: {err}")))?;
        for chunk in chunks {
            out.extend_from_slice(&chunk);
        }
        Ok((count, out))
    }

    pub fn export(&self, id: i64, filter: &Filter, path: &Path) -> Result<usize> {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let count = self.write_export(id, filter, file.as_file_mut())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|err| err.error)?;
        Ok(count)
    }

    fn write_export(&self, id: i64, filter: &Filter, file: &mut impl Write) -> Result<usize> {
        let (count, chunks) = self.capture_export(id, filter)?;
        for chunk in &chunks {
            file.write_all(chunk)?;
        }
        Ok(count)
    }

    fn capture_export(&self, id: i64, filter: &Filter) -> Result<(usize, Vec<Vec<u8>>)> {
        // A single SELECT keeps one snapshot. Its cursor drops before destination writes.
        let mut query = self.connection.prepare(&format!(
            "SELECT raw,transferred {WHERE_HISTORY} AND transferred>0 ORDER BY id",
        ))?;
        let mut rows = query.query(params![
            id,
            direction_param(filter),
            filter.text,
            filter.categories.0,
            retention_cutoff(),
            chain_param(filter),
            filter.errors_only,
        ])?;
        let mut count = 0;
        let mut remaining = self.limits.hard;
        let mut chunks = Vec::<Vec<u8>>::new();
        let mut chunk_limit = 0;
        while let Some(row) = rows.next()? {
            let raw = row
                .get_ref(0)?
                .as_blob()
                .map_err(|err| invalid(err.to_string()))?;
            let mut prefix = raw
                .get(..row.get::<_, usize>(1)?)
                .ok_or_else(|| invalid("Invalid captured byte count."))?;
            while !prefix.is_empty() {
                if let Some(chunk) = chunks.last_mut() {
                    let added = prefix.len().min(chunk_limit - chunk.len());
                    chunk.extend_from_slice(&prefix[..added]);
                    prefix = &prefix[added..];
                    if prefix.is_empty() {
                        break;
                    }
                }
                if remaining == 0 {
                    return Err(storage_pressure("The export exceeds the history hard cap."));
                }
                chunk_limit = remaining.min(MIB);
                let mut chunk = Vec::new();
                chunk
                    .try_reserve_exact(chunk_limit)
                    .map_err(|err| invalid(format!("Cannot allocate export buffer: {err}")))?;
                remaining -= chunk_limit;
                chunks.push(chunk);
            }
            count += 1;
        }
        Ok((count, chunks))
    }
}

/// Converts a user-supplied sequence value into a valid FIX next-sequence
/// number (`1..=SEQ_MAX`). Entering `0` resets to the start of a session
/// (next MsgSeqNum = 1).
pub fn normalize_sequence(value: u64) -> Result<u64> {
    if value > SEQ_MAX {
        return Err(invalid("Sequence number exceeds the storage limit."));
    }
    Ok(value.max(1))
}

fn trim_oldest(
    tx: &Transaction<'_>,
    mut bytes: usize,
    target: usize,
    last_eligible: i64,
    pins: &str,
) -> Result<usize> {
    if bytes <= target {
        return Ok(bytes);
    }
    let last = {
        let mut query = tx.prepare(
            "SELECT id,charge FROM history WHERE id<=?1
            AND id NOT IN (SELECT value FROM json_each(?2)) ORDER BY id LIMIT ?3",
        )?;
        let mut rows = query.query(params![last_eligible, pins, TRIM_ROWS])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            last = Some(row.get::<_, i64>(0)?);
            bytes -= row.get::<_, usize>(1)?;
            if bytes <= target {
                break;
            }
        }
        last
    };
    if let Some(last) = last {
        tx.execute(
            "DELETE FROM history WHERE id<=?1 AND id NOT IN (SELECT value FROM json_each(?2))",
            params![last, pins],
        )?;
    }
    Ok(bytes)
}

fn schema_version(connection: &Connection) -> rusqlite::Result<u32> {
    connection.query_row("PRAGMA user_version", [], |row| row.get(0))
}

fn database_fault(code: i32, message: &str) -> crate::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(code), Some(message.into())).into()
}

fn storage_pressure(message: &str) -> crate::Error {
    database_fault(ffi::SQLITE_FULL, message)
}

fn history_bytes(connection: &Connection) -> Result<usize> {
    Ok(
        connection.query_row("SELECT bytes FROM history_quota WHERE id=1", [], |row| {
            row.get(0)
        })?,
    )
}

const WHERE_HISTORY: &str = "FROM history WHERE profile=?1 AND (?2 IS NULL OR direction=?2)
 AND (?3='' OR instr(lower(CAST(raw AS TEXT)),lower(?3))>0 OR instr(lower(summary),lower(?3))>0
     OR instr(lower(status),lower(?3))>0)
 AND (?4 & CASE WHEN kind='0' THEN 4 WHEN kind IN ('1','2','3','4','5','A') THEN 2 ELSE 1 END)<>0
 AND time_ms>=?5
 AND (?6 IS NULL OR id IN (SELECT value FROM json_each(?6)))
 AND (?7=0 OR kind='3' OR status NOT IN ('Sent','Received')
     OR (kind IN ('8','9','j')
         AND NOT EXISTS (SELECT 1 FROM profile_dictionary WHERE profile=?1 AND orders=0)
         AND (kind<>'8' OR (instr(CAST(raw AS TEXT), char(1)||'39=8'||char(1))>0
         OR instr(CAST(raw AS TEXT), char(1)||'150=8'||char(1))>0))))";

fn retention_cutoff() -> u64 {
    now().0.saturating_sub(RETENTION_MS)
}

/// The chain rows as a JSON array for `json_each`.
fn chain_param(filter: &Filter) -> Option<String> {
    filter.chain.as_ref().map(|ids| {
        let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
        format!("[{}]", ids.join(","))
    })
}

fn direction_param(filter: &Filter) -> Option<bool> {
    filter.direction.map(|dir| dir == Direction::Sent)
}

fn read_entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        time: UtcMillis(row.get(1)?),
        direction: if row.get(2)? {
            Direction::Sent
        } else {
            Direction::Received
        },
        kind: row.get(3)?,
        seq: row.get(4)?,
        summary: row.get(5)?,
        status: row.get(6)?,
        transferred: row.get(7)?,
        raw: row.get(8)?,
    })
}

fn read_profile(row: &Row<'_>) -> rusqlite::Result<SavedProfile> {
    let version: String = row.get(2)?;
    let address: String = row.get(6)?;
    Ok(SavedProfile {
        id: row.get(0)?,
        profile: Profile {
            name: row.get(1)?,
            version: Version::from_begin_string(&version).ok_or(rusqlite::Error::InvalidQuery)?,
            sender: row.get(3)?,
            target: row.get(4)?,
            role: if row.get(5)? {
                Role::Acceptor
            } else {
                Role::Initiator
            },
            address: address.parse().map_err(|_| rusqlite::Error::InvalidQuery)?,
            heartbeat: row.get(7)?,
            dictionary: None,
        },
    })
}

fn save_dictionary(
    tx: &Transaction<'_>,
    id: i64,
    dictionary: Option<&SessionDictionary>,
) -> Result<()> {
    tx.execute("DELETE FROM profile_dictionary WHERE profile=?1", [id])?;
    if let Some(dictionary) = dictionary {
        tx.execute(
            "INSERT INTO profile_dictionary(profile,name,digest,orders,xml) VALUES(?1,?2,?3,?4,?5)",
            params![
                id,
                dictionary.name(),
                dictionary.digest(),
                dictionary.dialect().standard_orders(),
                dictionary.xml()
            ],
        )?;
    }
    Ok(())
}

fn remember(tx: &Transaction<'_>, id: i64, recent: i64, values: &OrderValues) -> Result<()> {
    let customer = values.customer.trim();
    let optional = encode_optional_tags(&values.optional);
    tx.execute(
        "INSERT INTO order_values(
            profile,symbol,side,order_type,quantity,price,stop_price,
            time_in_force,expire_date,customer,optional_tags,recent
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
         ON CONFLICT(profile,symbol) DO UPDATE SET
            side=excluded.side, order_type=excluded.order_type, quantity=excluded.quantity,
            price=excluded.price, stop_price=excluded.stop_price,
            time_in_force=excluded.time_in_force, expire_date=excluded.expire_date,
            customer=excluded.customer, optional_tags=excluded.optional_tags,
            recent=excluded.recent",
        params![
            id,
            values.symbol,
            values.side,
            values.order_type,
            values.quantity,
            values.price,
            values.stop_price,
            values.time_in_force,
            values.expire_date,
            customer,
            optional,
            recent
        ],
    )?;
    tx.execute(
        "DELETE FROM order_values WHERE profile=?1 AND symbol IN (
         SELECT symbol FROM order_values WHERE profile=?1 ORDER BY recent DESC LIMIT -1 OFFSET 256)",
        [id],
    )?;
    Ok(())
}

fn insert(
    tx: &Transaction<'_>,
    id: i64,
    dialect: Dialect,
    time: UtcMillis,
    packet: &Packet<'_>,
) -> Result<i64> {
    let mut decoder = dialect.decoder();
    let message = decoder.decode(packet.raw).ok();
    let fields = message.map(|msg| msg.fields());
    let kind = message.map_or(&[][..], |msg| msg.msg_type());
    let seq = fields
        .and_then(|f| f.get(tag::MSG_SEQ_NUM))
        .unwrap_or_default();
    let summary = fields.map_or_else(String::new, |fields| {
        [11, 55, 39, 150, 58]
            .into_iter()
            .filter_map(|tag| fields.get(tag))
            .map(|value| escape(value.get(..160).unwrap_or(value)))
            .collect::<Vec<_>>()
            .join("  ·  ")
    });
    let sent = packet.direction == Direction::Sent;
    let transferred = if sent { 0 } else { packet.raw.len() };
    tx.execute(
        "INSERT INTO history(profile,time_ms,direction,kind,seq,summary,status,raw,transferred,application)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![id,time.0,sent,escape(kind),escape(seq),summary,packet.status,packet.raw,
            transferred,!kind.is_empty() && !tag::msg_type::is_admin(kind)],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn escape(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut text = String::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b'\\' => text.push_str("\\\\"),
            32..=126 => text.push(char::from(*byte)),
            _ => {
                let _ = write!(text, "\\x{byte:02X}");
            }
        }
    }
    text
}

#[cfg(test)]
mod tests;
