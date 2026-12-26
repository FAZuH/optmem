use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rusqlite::Connection;
use rusqlite::ErrorCode;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::TransactionBehavior;
use rusqlite::params;

use super::Storage;
use super::StorageTransaction;
use super::check_level;
use super::legacy;
use crate::Block;
use crate::Config;
use crate::ConfigKey;
use crate::ConfigOverrides;
use crate::Error;
use crate::Memory;
use crate::NewMemory;
use crate::Result;
use crate::error::io;
use crate::parse_date;

/// The database inside a store directory.
pub const DATABASE_FILE: &str = "optmem.db";
const SCHEMA_VERSION: i64 = 1;
/// Rows without a named store belong to the default store.
const DEFAULT_STORE: &str = "";
const BUSY_TIMEOUT: Duration = Duration::from_secs(60);

/// `migrated` records how many notes `LOG.txt` held when it was converted, so
/// that later writes to it by an old binary can be noticed.
const SCHEMA: &str = "
CREATE TABLE notes (
    store TEXT NOT NULL DEFAULT '',
    id INTEGER NOT NULL CHECK (id >= 0),
    date TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (store, id)
) STRICT, WITHOUT ROWID;
CREATE TABLE summaries (
    store TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL CHECK (size >= 2),
    lo INTEGER NOT NULL CHECK (lo >= 0 AND lo % size = 0),
    text TEXT NOT NULL,
    PRIMARY KEY (store, size, lo)
) STRICT, WITHOUT ROWID;
CREATE TABLE config (
    store TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL,
    value INTEGER NOT NULL,
    PRIMARY KEY (store, name)
) STRICT, WITHOUT ROWID;
CREATE TABLE migrated (
    store TEXT NOT NULL DEFAULT '',
    log_records INTEGER NOT NULL,
    PRIMARY KEY (store)
) STRICT, WITHOUT ROWID;
";

/// SQLite storage in `optmem.db`, in WAL mode. Transactions take the database's
/// write lock, so they are serialized across handles and processes. The store
/// must be on a local filesystem.
#[derive(Debug)]
pub struct SqliteStorage {
    root: PathBuf,
    database: PathBuf,
    store: String,
    connection: Mutex<Connection>,
}

/// What a migration carried over, and what it could not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Migration {
    pub memories: u64,
    pub summaries: u64,
    pub warnings: Vec<String>,
}

impl SqliteStorage {
    /// Open an existing identity. Never creates a directory or a database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::attach(path.as_ref(), false, DEFAULT_STORE)
    }

    /// Create an identity explicitly; an existing one is opened unchanged.
    pub fn initialize(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root).map_err(|e| io(root, e))?;
        Self::attach(root, true, DEFAULT_STORE)
    }

    /// Open a named store in an existing identity. A missing store reads empty;
    /// the first note creates its rows.
    pub fn open_store(path: impl AsRef<Path>, store: &str) -> Result<Self> {
        crate::store::validate(store)?;
        Self::attach(path.as_ref(), false, store)
    }

    /// Initialize an identity and bind to a named store inside it.
    pub fn initialize_store(path: impl AsRef<Path>, store: &str) -> Result<Self> {
        crate::store::validate(store)?;
        let root = path.as_ref();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root).map_err(|e| io(root, e))?;
        Self::attach(root, true, store)
    }

    /// The store directory.
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// The selected store name; empty for the default store.
    pub fn store(&self) -> &str {
        &self.store
    }

    fn attach(root: &Path, create: bool, store: &str) -> Result<Self> {
        require_directory(root)?;
        let database = root.join(DATABASE_FILE);
        let log = legacy::log_records(root)?;
        // A directory with an old log is never an empty store.
        let absent = || match log {
            Some(_) => Error::Unmigrated(root.into()),
            None => Error::MissingStore(root.into()),
        };
        if !database.try_exists().map_err(|e| io(&database, e))? && (log.is_some() || !create) {
            return Err(absent());
        }
        let connection = connect(&database, create)?;
        let ready = has_schema(&connection, &database)?;
        if !ready && (log.is_some() || !create) {
            return Err(absent());
        }
        use_wal(&connection, &database)?;
        if !ready {
            let tx = begin(&connection, &database)?;
            create_schema(&tx, &database)?;
            tx.commit().map_err(failed(&database))?;
            sync_dir(root)?;
        }
        if let Some(records) = log {
            check_old_log(&connection, root, records)?;
        }
        Ok(Self {
            root: root.into(),
            database,
            store: store.into(),
            connection: Mutex::new(connection),
        })
    }

    /// Copy the old-format memory in `path` into `optmem.db` beside it. The old
    /// files are only read. Either everything is migrated or nothing is, and a
    /// database that already holds data is left alone.
    pub fn migrate(path: impl AsRef<Path>) -> Result<Migration> {
        let root = path.as_ref();
        require_directory(root)?;
        if legacy::log_records(root)?.is_none() {
            return Err(Error::Invalid(format!(
                "Nothing to migrate: {} has no LOG.txt.",
                root.display()
            )));
        }
        let database = root.join(DATABASE_FILE);
        let refused = || {
            Error::Invalid(format!(
                "{} already holds data; nothing was migrated.",
                database.display()
            ))
        };
        // Refuse before reading the old files, which may have fallen behind.
        if database.try_exists().map_err(|e| io(&database, e))? {
            let connection = connect(&database, false)?;
            if has_schema(&connection, &database)? && holds_data(&connection, &database)? {
                return Err(refused());
            }
        }

        // Held until the commit, so no old writer changes what is being copied.
        let _lock = legacy::lock(root)?;
        let old = legacy::read(root)?;
        create_private_like_log(root, &database)?;
        let connection = connect(&database, true)?;
        has_schema(&connection, &database)?;
        use_wal(&connection, &database)?;

        let tx = begin(&connection, &database)?;
        if !has_schema(&tx, &database)? {
            create_schema(&tx, &database)?;
        }
        if holds_data(&tx, &database)? {
            return Err(refused());
        }
        let error = failed(&database);
        for entry in &old.entries {
            insert_note(&tx, DEFAULT_STORE, entry.id, entry.date, &entry.text).map_err(&error)?;
        }
        for (block, text) in &old.summaries {
            insert_summary(&tx, DEFAULT_STORE, *block, text).map_err(&error)?;
        }
        insert_config(&tx, DEFAULT_STORE, &old.config).map_err(&error)?;
        tx.execute(
            "INSERT OR REPLACE INTO migrated (store, log_records) VALUES (?1, ?2)",
            params![DEFAULT_STORE, sql_integer(old.entries.len() as u64)?],
        )
        .map_err(&error)?;
        tx.commit().map_err(&error)?;
        sync_dir(root)?;

        Ok(Migration {
            memories: old.entries.len() as u64,
            summaries: old.summaries.len() as u64,
            warnings: old.warnings,
        })
    }
}

/// The sizes kept with one store in `root`, if there are any. Reading them never
/// creates anything. Old-format sizes are reachable only by migrating first.
pub(crate) fn stored_config_in(root: &Path, store: &str) -> Result<Option<ConfigOverrides>> {
    let database = root.join(DATABASE_FILE);
    let records = legacy::log_records(root)?;
    let connection = if database.try_exists().map_err(|e| io(&database, e))? {
        Some(connect(&database, false)?)
    } else {
        None
    };
    let ready = match &connection {
        Some(connection) => has_schema(connection, &database)?,
        None => false,
    };
    let unmigrated = match (&connection, records) {
        (_, None) => false,
        (Some(connection), Some(records)) if ready => {
            is_unmigrated(connection, &database, records)?
        }
        _ => true,
    };
    let config = root.join("config");
    if unmigrated && config.try_exists().map_err(|e| io(&config, e))? {
        return Err(Error::Unmigrated(root.into()));
    }
    match connection {
        Some(connection) if ready => select_config(&connection, &database, store).map(Some),
        _ => Ok(None),
    }
}

fn require_directory(root: &Path) -> Result<()> {
    match fs::metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io(
            root,
            std::io::Error::from(std::io::ErrorKind::NotADirectory),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::MissingStore(root.into())),
        Err(e) => Err(io(root, e)),
    }
}

fn failed(database: &Path) -> impl Fn(rusqlite::Error) -> Error {
    move |e| Error::Storage(format!("{}: {e}", database.display()))
}

/// The busy handler covers most waits, but SQLite skips it in a few cases, such
/// as two processes switching a new database to WAL at once.
fn wait_while_busy<T>(mut operation: impl FnMut() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match operation() {
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn connect(database: &Path, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let error = failed(database);
    let connection = Connection::open_with_flags(database, flags).map_err(&error)?;
    connection.busy_timeout(BUSY_TIMEOUT).map_err(&error)?;
    // A commit is durable when it returns, also on macOS.
    connection
        .execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA fullfsync = ON;
             PRAGMA checkpoint_fullfsync = ON;",
        )
        .map_err(&error)?;
    Ok(connection)
}

/// `false` for a database without a schema; an error for one that is not ours.
/// Reads only, so a refused database is left as it was.
fn has_schema(connection: &Connection, database: &Path) -> Result<bool> {
    // One statement, so a concurrent init cannot fall between the two values.
    let (version, objects): (i64, i64) = wait_while_busy(|| {
        connection.query_row(
            "SELECT (SELECT user_version FROM pragma_user_version),
                    (SELECT COUNT(*) FROM sqlite_schema)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    })
    .map_err(failed(database))?;
    match (version, objects) {
        (SCHEMA_VERSION, _) => Ok(true),
        (0, 0) => Ok(false),
        (0, _) => Err(Error::Storage(format!(
            "{} is not an OptMem database.",
            database.display()
        ))),
        _ => Err(Error::Storage(format!(
            "{} has schema version {version}; this program reads version {SCHEMA_VERSION}.",
            database.display()
        ))),
    }
}

fn use_wal(connection: &Connection, database: &Path) -> Result<()> {
    let mode: String =
        wait_while_busy(|| connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0)))
            .map_err(failed(database))?;
    if mode != "wal" {
        return Err(Error::Storage(format!(
            "{} cannot use WAL mode. A network filesystem is not supported.",
            database.display()
        )));
    }
    Ok(())
}

fn begin<'a>(connection: &'a Connection, database: &Path) -> Result<rusqlite::Transaction<'a>> {
    wait_while_busy(|| {
        rusqlite::Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
    })
    .map_err(failed(database))
}

/// Call inside a write transaction; a schema created meanwhile is kept.
fn create_schema(connection: &Connection, database: &Path) -> Result<()> {
    if has_schema(connection, database)? {
        return Ok(());
    }
    let error = failed(database);
    connection.execute_batch(SCHEMA).map_err(&error)?;
    connection
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(&error)
}

fn holds_data(connection: &Connection, database: &Path) -> Result<bool> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM notes)
                 OR EXISTS (SELECT 1 FROM summaries)
                 OR EXISTS (SELECT 1 FROM config)",
            [],
            |row| row.get(0),
        )
        .map_err(failed(database))
}

fn migrated_records(connection: &Connection, database: &Path) -> Result<Option<u64>> {
    let records: Option<i64> = connection
        .query_row(
            "SELECT log_records FROM migrated WHERE store = ?1",
            [DEFAULT_STORE],
            |row| row.get(0),
        )
        .optional()
        .map_err(failed(database))?;
    Ok(records.map(|n| n.max(0) as u64))
}

/// Notes in the old log, none here and no record of a migration: the database is
/// not this memory yet.
fn is_unmigrated(connection: &Connection, database: &Path, records: u64) -> Result<bool> {
    Ok(records > 0
        && migrated_records(connection, database)?.is_none()
        && last_id(connection, DEFAULT_STORE)
            .map_err(failed(database))?
            .is_none())
}

fn check_old_log(connection: &Connection, root: &Path, records: u64) -> Result<()> {
    let database = root.join(DATABASE_FILE);
    if is_unmigrated(connection, &database, records)? {
        return Err(Error::Unmigrated(root.into()));
    }
    let added = records.saturating_sub(migrated_records(connection, &database)?.unwrap_or(0));
    if added > 0 {
        // A closed stderr must not stop the memory from opening.
        let _ = writeln!(
            std::io::stderr(),
            "warning: {} holds {added} note(s) that are not in {DATABASE_FILE}; an old memo binary is probably still writing there. Update it, add those notes again with memo note, then move LOG.txt away.",
            root.join(legacy::LOG_FILE).display()
        );
    }
    Ok(())
}

/// The database holds what the log holds, so it gets the log's permissions.
fn create_private_like_log(root: &Path, database: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        let log = root.join(legacy::LOG_FILE);
        let mode = fs::metadata(&log)
            .map_err(|e| io(&log, e))?
            .permissions()
            .mode();
        // The owner must be able to write it even if the log was made read-only.
        options.mode(mode & 0o777 | 0o600);
    }
    #[cfg(not(unix))]
    let _ = root;
    match options.open(database) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io(database, e)),
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|e| io(path, e))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn sql_integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Storage(format!("{value} is too large to store")))
}

fn last_summary_lo(
    connection: &Connection,
    database: &Path,
    store: &str,
    size: u64,
) -> Result<Option<u64>> {
    check_level(size)?;
    let Ok(signed_size) = i64::try_from(size) else {
        return Ok(None);
    };
    let last: Option<i64> = connection
        .query_row(
            "SELECT lo FROM summaries WHERE store = ?1 AND size = ?2 ORDER BY lo DESC LIMIT 1",
            params![store, signed_size],
            |row| row.get(0),
        )
        .optional()
        .map_err(failed(database))?;
    Ok(last.map(|lo| lo as u64))
}

fn last_id(connection: &Connection, store: &str) -> rusqlite::Result<Option<i64>> {
    connection
        .query_row(
            "SELECT id FROM notes WHERE store = ?1 ORDER BY id DESC LIMIT 1",
            [store],
            |row| row.get(0),
        )
        .optional()
}

fn insert_note(
    connection: &Connection,
    store: &str,
    id: u64,
    date: chrono::NaiveDate,
    text: &str,
) -> rusqlite::Result<()> {
    connection
        .execute(
            "INSERT INTO notes (store, id, date, text) VALUES (?1, ?2, ?3, ?4)",
            params![store, signed(id)?, date.to_string(), text],
        )
        .map(drop)
}

fn insert_summary(
    connection: &Connection,
    store: &str,
    block: Block,
    text: &str,
) -> rusqlite::Result<()> {
    connection
        .execute(
            "INSERT INTO summaries (store, size, lo, text) VALUES (?1, ?2, ?3, ?4)",
            params![store, signed(block.size())?, signed(block.lo())?, text],
        )
        .map(drop)
}

fn insert_config(
    connection: &Connection,
    store: &str,
    overrides: &ConfigOverrides,
) -> rusqlite::Result<()> {
    for (key, &value) in overrides {
        connection.execute(
            "INSERT INTO config (store, name, value) VALUES (?1, ?2, ?3)",
            params![store, key.to_string(), signed(value as u64)?],
        )?;
    }
    Ok(())
}

fn signed(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
}

fn select_config(connection: &Connection, database: &Path, store: &str) -> Result<ConfigOverrides> {
    let error = failed(database);
    let mut statement = connection
        .prepare("SELECT name, value FROM config WHERE store = ?1")
        .map_err(&error)?;
    let rows = statement
        .query_map([store], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(&error)?;
    let mut overrides = ConfigOverrides::new();
    for row in rows {
        let (name, value) = row.map_err(&error)?;
        let bad = |e: Error| Error::Invalid(format!("{} config: {e}", database.display()));
        let key: ConfigKey = name.parse().map_err(bad)?;
        let value = usize::try_from(value).map_err(|_| {
            bad(Error::Invalid(format!(
                "{key} must be a positive whole number."
            )))
        })?;
        key.validate(value).map_err(bad)?;
        overrides.insert(key, value);
    }
    Ok(overrides)
}

struct Transaction<'a> {
    connection: MutexGuard<'a, Connection>,
    database: &'a Path,
    store: &'a str,
    /// A write reached the database only in part.
    poisoned: bool,
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.connection.is_autocommit() {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

impl Storage for SqliteStorage {
    fn transaction(&self) -> Result<Box<dyn StorageTransaction + '_>> {
        // A panic while the lock was held has already rolled back, in Drop.
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        wait_while_busy(|| connection.execute_batch("BEGIN IMMEDIATE"))
            .map_err(failed(&self.database))?;
        Ok(Box::new(Transaction {
            connection,
            database: &self.database,
            store: &self.store,
            poisoned: false,
        }))
    }
}

impl Transaction<'_> {
    /// SQLite ends a transaction by itself after some errors. Anything written
    /// after that would be persisted on its own, so refuse.
    fn require_open(&self) -> Result<()> {
        if self.connection.is_autocommit() {
            return Err(Error::Storage(format!(
                "{}: the transaction was rolled back; nothing was saved.",
                self.database.display()
            )));
        }
        Ok(())
    }

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.require_open()?;
        let result = operation(&self.connection);
        self.poisoned |= result.is_err();
        result.map_err(failed(self.database))
    }
}

impl StorageTransaction for Transaction<'_> {
    fn entry_count(&mut self) -> Result<u64> {
        let last = last_id(&self.connection, self.store).map_err(failed(self.database))?;
        Ok(last.map_or(0, |id| id as u64 + 1))
    }

    fn read_entries(&mut self, lo: u64, hi: u64) -> Result<Vec<Memory>> {
        if lo > hi || hi > self.entry_count()? {
            return Err(Error::Invalid("Entry range is beyond the memory.".into()));
        }
        let error = failed(self.database);
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, date, text FROM notes
                 WHERE store = ?1 AND id >= ?2 AND id < ?3 ORDER BY id",
            )
            .map_err(&error)?;
        let mut rows = statement
            .query(params![self.store, sql_integer(lo)?, sql_integer(hi)?])
            .map_err(&error)?;
        let mut out = Vec::new();
        let mut id = lo;
        let missing = |id| Error::CorruptLog {
            id,
            reason: "missing".into(),
        };
        while let Some(row) = rows.next().map_err(&error)? {
            if row.get::<_, i64>(0).map_err(&error)? as u64 != id {
                return Err(missing(id));
            }
            let bad = |reason: String| Error::CorruptLog { id, reason };
            let date: String = row.get(1).map_err(|e| bad(e.to_string()))?;
            let date = parse_date(&date).map_err(|e| bad(e.to_string()))?;
            let text: String = row.get(2).map_err(|e| bad(e.to_string()))?;
            out.push(Memory { id, date, text });
            id += 1;
        }
        if id != hi {
            return Err(missing(id));
        }
        Ok(out)
    }

    fn append_entries(&mut self, entries: &[NewMemory]) -> Result<u64> {
        let base = self.entry_count()?;
        let store = self.store;
        self.write(|connection| {
            for (entry, id) in entries.iter().zip(base..) {
                insert_note(connection, store, id, entry.date, &entry.text)?;
            }
            Ok(())
        })?;
        Ok(base)
    }

    fn update_entry_text(&mut self, id: u64, text: &str) -> Result<()> {
        let store = self.store;
        let changed = self.write(|connection| {
            connection.execute(
                "UPDATE notes SET text = ?1 WHERE store = ?2 AND id = ?3",
                params![text, store, signed(id)?],
            )
        })?;
        if changed == 1 {
            Ok(())
        } else {
            Err(Error::CorruptLog {
                id,
                reason: "missing".into(),
            })
        }
    }

    fn summary_count(&mut self, size: u64) -> Result<u64> {
        check_level(size)?;
        let Ok(signed_size) = i64::try_from(size) else {
            return Ok(0);
        };
        let count: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM summaries WHERE store = ?1 AND size = ?2",
                params![self.store, signed_size],
                |row| row.get(0),
            )
            .map_err(failed(self.database))?;
        Ok(count.max(0) as u64)
    }

    fn summaries_from(&mut self, size: u64, from: u64) -> Result<Vec<Block>> {
        check_level(size)?;
        let (Ok(signed_size), Ok(signed_from)) = (i64::try_from(size), i64::try_from(from)) else {
            return Ok(Vec::new());
        };
        let error = failed(self.database);
        let mut statement = self
            .connection
            .prepare(
                "SELECT lo FROM summaries
                 WHERE store = ?1 AND size = ?2 AND lo >= ?3 ORDER BY lo",
            )
            .map_err(&error)?;
        let rows = statement
            .query_map(params![self.store, signed_size, signed_from], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(&error)?;
        let mut blocks = Vec::new();
        for row in rows {
            let lo = row.map_err(&error)?;
            let lo = u64::try_from(lo).map_err(|_| {
                Error::Storage(format!(
                    "{}: negative summary lo {lo}",
                    self.database.display()
                ))
            })?;
            blocks.push(Block::new(lo, lo + size)?);
        }
        Ok(blocks)
    }

    fn read_summary(&mut self, block: Block) -> Result<Option<String>> {
        block.require_summary()?;
        let (Ok(size), Ok(lo)) = (i64::try_from(block.size()), i64::try_from(block.lo())) else {
            return Ok(None);
        };
        let corrupt = |reason: &str| Error::CorruptSummary {
            block,
            reason: reason.into(),
        };
        let text: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT CAST(text AS BLOB) FROM summaries
                 WHERE store = ?1 AND size = ?2 AND lo = ?3",
                params![self.store, size, lo],
                |row| row.get(0),
            )
            .optional()
            .map_err(failed(self.database))?;
        let Some(text) = text else {
            return Ok(None);
        };
        let text = String::from_utf8(text).map_err(|_| corrupt("not valid UTF-8"))?;
        match text.trim_end() {
            "" => Err(corrupt("blank")),
            text => Ok(Some(text.to_owned())),
        }
    }

    fn append_summary(&mut self, block: Block, text: &str) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let expected = last_summary_lo(&self.connection, self.database, self.store, size)?
            .map_or(Some(0), |lo| lo.checked_add(size));
        if Some(block.lo()) != expected {
            return Err(Error::Storage(
                "summary append is not at the next slot".into(),
            ));
        }
        let store = self.store;
        self.write(|connection| insert_summary(connection, store, block, text))
    }

    fn write_summary(&mut self, block: Block, text: &str) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let high_water = last_summary_lo(&self.connection, self.database, self.store, size)?
            .map_or(0, |lo| lo / size + 1);
        if block.lo() / size > high_water {
            return Err(Error::Storage(
                "summary write is not at a contiguous slot".into(),
            ));
        }
        let store = self.store;
        self.write(|connection| {
            connection
                .execute(
                    "INSERT INTO summaries (store, size, lo, text) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(store, size, lo) DO UPDATE SET text = excluded.text",
                    params![store, signed(block.size())?, signed(block.lo())?, text],
                )
                .map(drop)
        })
    }

    fn delete_summary(&mut self, block: Block) -> Result<()> {
        block.require_summary()?;
        let store = self.store;
        self.write(|connection| {
            connection.execute(
                "DELETE FROM summaries WHERE store = ?1 AND size = ?2 AND lo = ?3",
                params![store, signed(block.size())?, signed(block.lo())?],
            )
        })?;
        Ok(())
    }

    fn truncate_summaries(&mut self, size: u64, keep: u64) -> Result<()> {
        check_level(size)?;
        let (Ok(signed_size), Ok(from)) = (
            i64::try_from(size),
            i64::try_from(keep.saturating_mul(size)),
        ) else {
            return Ok(());
        };
        let store = self.store;
        self.write(|connection| {
            connection.execute(
                "DELETE FROM summaries WHERE store = ?1 AND size = ?2 AND lo >= ?3",
                params![store, signed_size, from],
            )
        })?;
        Ok(())
    }

    fn read_config(&mut self) -> Result<ConfigOverrides> {
        select_config(&self.connection, self.database, self.store)
    }

    fn write_config(&mut self, overrides: &ConfigOverrides) -> Result<()> {
        Config::from_overrides(overrides)?;
        let store = self.store;
        self.write(|connection| {
            connection.execute("DELETE FROM config WHERE store = ?1", [store])?;
            insert_config(connection, store, overrides)
        })
    }

    fn commit(self: Box<Self>) -> Result<()> {
        if self.poisoned {
            return Err(Error::Storage(format!(
                "{}: an earlier write failed; nothing was saved.",
                self.database.display()
            )));
        }
        self.require_open()?;
        wait_while_busy(|| self.connection.execute_batch("COMMIT")).map_err(failed(self.database))
    }
}
