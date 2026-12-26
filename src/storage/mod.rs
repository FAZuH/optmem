//! Backend contract. Algorithms depend only on these logical records, never on files.
//!
//! A transaction is an exclusive, consistent view across entries, summaries and config.
//! It lasts until it is committed or dropped. `commit` persists every write made in it,
//! durably by the time it returns; dropping it without `commit` persists none of them.
//! A transaction in which a write failed must not commit a part of what it wrote.
//! Implementations must serialize transactions across all handles to the same store.
//! Raw IDs are contiguous and immutable; raw text may be blank after an edit.
//! Summaries are stored per aligned block and may have gaps, which read as missing.
//! Missing summaries return `None`; corrupt records and I/O failures are errors.
//! The engine validates all input before calling write methods. Direct callers of
//! these low-level methods are responsible for the same date, text and range checks.

mod legacy;
mod memory;
mod sqlite;

use std::path::Path;

pub use memory::MemoryStorage;
pub use sqlite::DATABASE_FILE;
pub use sqlite::Migration;
pub use sqlite::SqliteStorage;
pub(crate) use sqlite::stored_config_in;

use crate::Block;
use crate::ConfigOverrides;
use crate::Memory;
use crate::NewMemory;
use crate::Result;
use crate::error::io;

/// Object-safe storage interface, usable as `Box<dyn Storage>` or `Arc<dyn Storage>`.
pub trait Storage: Send + Sync {
    fn transaction(&self) -> Result<Box<dyn StorageTransaction + '_>>;
}

pub trait StorageTransaction {
    fn entry_count(&mut self) -> Result<u64>;
    /// Return exactly `[lo,hi)`, in ID order; out-of-bounds ranges are errors.
    fn read_entries(&mut self, lo: u64, hi: u64) -> Result<Vec<Memory>>;
    /// Append an already validated batch and assign IDs inside this transaction.
    fn append_entries(&mut self, entries: &[NewMemory]) -> Result<u64>;
    /// Overwrite the text of an existing note in place, keeping its id and date.
    fn update_entry_text(&mut self, id: u64, text: &str) -> Result<()>;
    /// Number of summary records present at `size`, including corrupt ones.
    fn summary_count(&mut self, size: u64) -> Result<u64>;
    /// Blocks of records present at `size` with `lo >= from`, in block order.
    fn summaries_from(&mut self, size: u64, from: u64) -> Result<Vec<Block>>;
    fn read_summary(&mut self, block: Block) -> Result<Option<String>>;
    /// Append only at the level's next slot; reject attempts to overwrite or skip.
    fn append_summary(&mut self, block: Block, text: &str) -> Result<()>;
    /// Write a summary at `block`, filling its next slot or replacing a corrupt record.
    /// The engine validates that no settled summary is overwritten.
    fn write_summary(&mut self, block: Block, text: &str) -> Result<()>;
    /// Remove the summary at `block`, if one exists.
    fn delete_summary(&mut self, block: Block) -> Result<()>;
    /// Remove a suffix of one level, leaving at most `keep` records.
    fn truncate_summaries(&mut self, size: u64, keep: u64) -> Result<()>;
    fn read_config(&mut self) -> Result<ConfigOverrides>;
    fn write_config(&mut self, overrides: &ConfigOverrides) -> Result<()>;
    /// Persist this transaction's writes, all or none.
    fn commit(self: Box<Self>) -> Result<()>;
}

impl<T: Storage + ?Sized> Storage for Box<T> {
    fn transaction(&self) -> Result<Box<dyn StorageTransaction + '_>> {
        (**self).transaction()
    }
}

impl<T: Storage + ?Sized> Storage for std::sync::Arc<T> {
    fn transaction(&self) -> Result<Box<dyn StorageTransaction + '_>> {
        (**self).transaction()
    }
}

/// Whether a directory holds a memory, in the current format or one to migrate.
pub(crate) fn holds_memory(dir: &Path) -> Result<bool> {
    for name in [DATABASE_FILE, legacy::LOG_FILE] {
        if dir.join(name).try_exists().map_err(|e| io(dir, e))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn check_level(size: u64) -> Result<()> {
    if size < 2 || !size.is_power_of_two() {
        return Err(crate::Error::Invalid(format!(
            "{size} is not a summary level."
        )));
    }
    Ok(())
}
