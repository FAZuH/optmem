//! Permanent, append-only agent memory with a rebuildable binary summary tree.
//!
//! ```
//! use chrono::NaiveDate;
//! use optmem::{OptMem, storage::MemoryStorage, Wake};
//! let memory = OptMem::new(MemoryStorage::new());
//! memory.note(NaiveDate::from_ymd_opt(2026, 10, 7).unwrap(), "Use Rust for the library")?;
//! assert!(matches!(memory.wake(1, None)?, Wake::Ready(_)));
//! # Ok::<(), optmem::Error>(())
//! ```

mod blocks;
mod error;
pub mod instructions;
mod model;
pub mod settings;
pub mod storage;
pub mod store;

use std::collections::VecDeque;
use std::io::BufRead;

pub use blocks::cover;
use chrono::Datelike;
use chrono::NaiveDate;
pub use error::Error;
pub use error::Result;
pub use model::*;
use regex::RegexBuilder;
use storage::Storage;
use storage::StorageTransaction;

pub const RAW_MAX: u64 = 16;

/// The storage-independent engine. Dates are supplied by the caller; no clock or
/// filesystem is consulted by the engine. Summarization is supplied by the agent.
pub struct OptMem<S: Storage> {
    storage: S,
    config: Option<Config>,
}

impl<S: Storage> OptMem<S> {
    pub fn new(storage: S) -> Self {
        Self {
            storage,
            config: None,
        }
    }

    /// Use caller-supplied settings without reading or writing backend config.
    /// Applications can load these from a user config; library callers need no files.
    pub fn with_config(storage: S, config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            storage,
            config: Some(config),
        })
    }

    fn transaction_config(&self, tx: &mut dyn StorageTransaction) -> Result<Config> {
        match &self.config {
            Some(config) => Ok(config.clone()),
            None => Config::from_overrides(&tx.read_config()?),
        }
    }
    pub fn storage(&self) -> &S {
        &self.storage
    }
    pub fn into_storage(self) -> S {
        self.storage
    }

    pub fn len(&self) -> Result<u64> {
        self.storage.transaction()?.entry_count()
    }
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    pub fn config(&self) -> Result<Config> {
        self.transaction_config(&mut *self.storage.transaction()?)
    }

    /// Backend-local overrides, excluding caller-supplied settings from with_config.
    pub fn config_overrides(&self) -> Result<ConfigOverrides> {
        self.storage.transaction()?.read_config()
    }

    /// Apply all changes together. `None` restores a key's default.
    pub fn configure(&self, changes: &[(ConfigKey, Option<usize>)]) -> Result<ConfigOverrides> {
        if self.config.is_some() {
            return Err(Error::Invalid(
                "Settings are supplied by the caller; update its config and reopen the engine."
                    .into(),
            ));
        }
        let mut tx = self.storage.transaction()?;
        let mut overrides = tx.read_config()?;
        for &(key, value) in changes {
            if let Some(value) = value {
                key.validate(value)?;
                overrides.insert(key, value);
            } else {
                overrides.remove(&key);
            }
        }
        tx.write_config(&overrides)?;
        tx.commit()?;
        Ok(overrides)
    }

    pub fn note(&self, date: NaiveDate, text: &str) -> Result<Memory> {
        validate_date(date)?;
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let text = check_text(text, config.entry_chars)?;
        let id = tx.append_entries(&[NewMemory {
            date,
            text: text.clone(),
        }])?;
        tx.commit()?;
        Ok(Memory { id, date, text })
    }

    /// Change a note's text in place, keeping its id, date and position. Blank
    /// text is allowed; covering summaries are reported before the edit and are
    /// removed only when `drop_summaries` is set, in the same transaction.
    pub fn edit(&self, id: u64, text: &str, drop_summaries: bool) -> Result<EditOutcome> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        if id >= count {
            return Err(Error::MissingNote { id, count });
        }
        let text = check_editable_text(text, config.entry_chars)?;
        let entry = tx.read_entries(id, id + 1)?.remove(0);
        let mut summaries = Vec::new();
        let mut dropped = Vec::new();
        let mut size = 2;
        while size <= count {
            let lo = id / size * size;
            let Some(block) = (lo + size <= count)
                .then(|| Block::new(lo, lo + size))
                .transpose()?
            else {
                break;
            };
            match tx.read_summary(block) {
                Ok(Some(text)) => {
                    summaries.push(CoveringSummary { block, text });
                    if drop_summaries {
                        dropped.push(block);
                    }
                }
                Ok(None) => {}
                Err(Error::CorruptSummary { .. }) => {
                    if drop_summaries {
                        dropped.push(block);
                    }
                }
                Err(error) => return Err(error),
            }
            let Some(next) = size.checked_mul(2) else {
                break;
            };
            size = next;
        }
        tx.update_entry_text(id, &text)?;
        if drop_summaries {
            for &block in &dropped {
                tx.delete_summary(block)?;
            }
        }
        tx.commit()?;
        Ok(EditOutcome {
            memory: Memory {
                id: entry.id,
                date: entry.date,
                text,
            },
            summaries,
            dropped,
        })
    }

    /// Import `YYYY-MM-DD <text>` lines. Validate the entire input before writing;
    /// dates must be nondecreasing, including against the current last entry.
    pub fn import<R: BufRead>(&self, source: R) -> Result<ImportResult> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        let mut last = if count == 0 {
            None
        } else {
            Some(tx.read_entries(count - 1, count)?[0].date)
        };
        let mut entries = Vec::new();
        for (i, line) in source.lines().enumerate() {
            let line = line.map_err(|e| {
                Error::Invalid(format!("line {}: import must be UTF-8 text: {e}", i + 1))
            })?;
            if line.trim().is_empty() {
                continue;
            }
            let problem = |e: Error| Error::Invalid(format!("line {}: {e}", i + 1));
            let (date, text) = line
                .split_once(' ')
                .ok_or_else(|| problem(Error::Invalid("expected 'YYYY-MM-DD <text>'.".into())))?;
            let date = parse_date(date).map_err(problem)?;
            if let Some(previous) = last
                && date < previous
            {
                return Err(problem(Error::Invalid(format!(
                    "date {date} precedes the previous memory ({previous})."
                ))));
            }
            entries.push(NewMemory {
                date,
                text: check_text(text, config.entry_chars).map_err(problem)?,
            });
            last = Some(date);
        }
        if entries.is_empty() {
            return Err(Error::Invalid("Import has no memories.".into()));
        }
        let first_id = tx.append_entries(&entries)?;
        let count = entries.len() as u64;
        let pending = pending_count(&mut *tx, first_id + count)?;
        tx.commit()?;
        Ok(ImportResult {
            first_id,
            count,
            pending,
        })
    }

    pub fn pending_count(&self, snapshot: Option<u64>) -> Result<u64> {
        let mut tx = self.storage.transaction()?;
        let count = snapshot_count(&mut *tx, snapshot)?;
        pending_count(&mut *tx, count)
    }

    pub fn next_compression(&self, snapshot: Option<u64>) -> Result<Option<CompressionRequest>> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = snapshot_count(&mut *tx, snapshot)?;
        next_request(&mut *tx, count, &config)
    }

    /// All blocks whose summary is missing, blank or corrupt and whose sources
    /// exist, in build order (small size first, then lo).
    pub fn due_jobs(&self) -> Result<Vec<DueJob>> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        scan_due(&mut *tx, count, &config, false)
    }

    /// The version a due block would be submitted with, or `None` when the
    /// block already has a settled summary or is not due.
    pub fn current_version(&self, block: Block) -> Result<Option<String>> {
        block.require_summary()?;
        let mut tx = self.storage.transaction()?;
        self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        if read_valid_summary(&mut *tx, block)?.is_some() {
            return Ok(None);
        }
        let Some(sources) = sources_for_block(&mut *tx, block, count)? else {
            return Ok(None);
        };
        let notes = tx.read_entries(block.lo(), block.hi())?;
        Ok(Some(version_for(block, &sources, &notes)))
    }

    /// A block may only be submitted when it is the next due job and its version
    /// matches the sources inside this transaction. Resubmitting an already
    /// settled block is harmless and never overwrites its summary.
    pub fn submit_summary(&self, block: Block, version: &str, text: &str) -> Result<SummaryStatus> {
        block.require_summary()?;
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        let text = check_text(text, config.entry_chars)?;
        if read_valid_summary(&mut *tx, block)?.is_some() {
            return Ok(SummaryStatus::AlreadySettled);
        }
        if block.hi() > count {
            return Err(Error::Invalid(format!(
                "Block #{block} is not due: it is outside the memory."
            )));
        }
        let Some(job) = scan_due(&mut *tx, count, &config, true)?.into_iter().next() else {
            return Err(Error::Invalid(format!(
                "Block #{block} is not due: nothing is waiting for a summary."
            )));
        };
        if job.block != block {
            return Err(Error::WrongBlock {
                requested: block,
                next: job.block,
            });
        }
        if job.version != version {
            return Err(Error::StaleVersion {
                block,
                next: job.block,
            });
        }
        tx.write_summary(block, &text)?;
        tx.commit()?;
        Ok(SummaryStatus::Saved)
    }

    /// Drop existing summaries from `block` onward at its level, and existing
    /// ancestor summaries covering it onward. The raw log is untouched.
    pub fn forget(&self, block: Block) -> Result<Vec<Block>> {
        block.require_summary()?;
        let mut tx = self.storage.transaction()?;
        self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        if !summary_present(&mut *tx, block)? {
            return Err(Error::Invalid(format!("No summary at {block}.")));
        }
        let mut levels = Vec::new();
        let mut gone = Vec::new();
        let mut size = block.size();
        while size <= count {
            let keep = block.lo() / size;
            let from = keep * size;
            let present = tx.summaries_from(size, from)?;
            if !present.is_empty() {
                gone.extend(present);
                levels.push((size, keep));
            }
            let Some(next) = size.checked_mul(2) else {
                break;
            };
            size = next;
        }
        for (size, keep) in levels.into_iter().rev() {
            tx.truncate_summaries(size, keep)?;
        }
        tx.commit()?;
        Ok(gone)
    }

    pub fn zoom(&self, block: Block) -> Result<Vec<MemoryView>> {
        let halves = block.halves()?;
        let mut tx = self.storage.transaction()?;
        self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        if block.lo() >= count {
            return Err(Error::Invalid(format!(
                "#{block} is beyond the memory: it holds {count} memories. Run wake."
            )));
        }
        halves
            .into_iter()
            .filter(|b| b.lo() < count)
            .map(|b| view(&mut *tx, b))
            .collect()
    }

    /// Render a bounded page as of a fixed entry count. Pass the returned snapshot
    /// when reading subsequent pages, so notes arriving between pages cannot shift it.
    /// Missing summaries expand to the notes underneath, so wake is always ready.
    pub fn wake(&self, part: usize, snapshot: Option<u64>) -> Result<Wake> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = snapshot_count(&mut *tx, snapshot)?;
        let mut entries = Vec::new();
        for block in cover(count, config.wake_lines)? {
            entries.extend(expand_view(&mut *tx, block)?);
        }
        let pages = paginate(entries, &config);
        if part == 0 || part > pages.len() {
            return Err(Error::Invalid(format!(
                "No part {part}: the memory has {} parts. Run wake.",
                pages.len()
            )));
        }
        let next_compression = if part == pages.len() {
            next_request(&mut *tx, count, &config)?
        } else {
            None
        };
        Ok(Wake::Ready(WakePage {
            snapshot: count,
            part,
            total_parts: pages.len(),
            entries: pages.into_iter().nth(part - 1).expect("validated page"),
            next_compression,
        }))
    }

    /// Render the bounded memory view as one line per selected note or summary,
    /// at most `max_lines` lines, without compression prompts or clock text. A
    /// summary that is missing, blank or corrupt expands into the notes below it.
    /// Small budgets cut the finest-tile view at a line boundary instead of
    /// failing. The result is byte-identical until a note or summary changes.
    pub fn view(&self, max_lines: Option<usize>) -> Result<String> {
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        let limit = max_lines.unwrap_or(config.wake_lines);
        if count == 0 || limit == 0 {
            return Ok(String::new());
        }
        // `cover` needs at least one block per set bit of `count`; render that
        // finest minimal cover, expand missing summaries, then cut at the limit.
        let budget = limit.max(count.count_ones() as usize);
        let mut entries = Vec::new();
        for block in cover(count, budget)? {
            entries.extend(expand_view(&mut *tx, block)?);
        }
        let mut body = String::new();
        for entry in entries.iter().take(limit) {
            body.push_str(&entry.to_string());
            body.push('\n');
        }
        Ok(body)
    }

    /// Case-insensitive Rust regex search over full raw lines, including IDs and dates.
    /// Scan in bounded chunks and retain only the newest matches fitting PART_CHARS.
    pub fn recall(&self, pattern: &str) -> Result<Recall> {
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| Error::Invalid(format!("bad regex: {e}")))?;
        let mut tx = self.storage.transaction()?;
        let config = self.transaction_config(&mut *tx)?;
        let count = tx.entry_count()?;
        let mut matches = VecDeque::new();
        let mut total_matches = 0;
        let mut bytes = 0;
        let mut lo = 0;
        while lo < count {
            let hi = lo.saturating_add(4096).min(count);
            for entry in tx.read_entries(lo, hi)? {
                let line = entry.to_string();
                if regex.is_match(&line) {
                    total_matches += 1;
                    let size = line.len() + 1;
                    matches.push_back((entry, size));
                    bytes += size;
                    while bytes > config.part_chars {
                        bytes -= matches
                            .pop_front()
                            .expect("over-budget queue is nonempty")
                            .1;
                    }
                }
            }
            lo = hi;
        }
        Ok(Recall {
            entries: matches.into_iter().map(|(e, _)| e).collect(),
            total_matches,
        })
    }
}

fn check_editable_text(text: &str, max_bytes: usize) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    check_line(text, max_bytes).map(str::to_owned)
}

fn check_text(text: &str, max_bytes: usize) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Invalid(
            "Empty. A memory is one line of text.".into(),
        ));
    }
    check_line(text, max_bytes).map(str::to_owned)
}

fn check_line(text: &str, max_bytes: usize) -> Result<&str> {
    if text.contains(['\n', '\r']) {
        return Err(Error::Invalid(
            "A memory is one line: merge multiple lines, or note them separately.".into(),
        ));
    }
    if text.len() > max_bytes {
        return Err(Error::Invalid(format!(
            "Too long: {} bytes, limit {max_bytes}. Compress it further.",
            text.len()
        )));
    }
    Ok(text)
}

fn validate_date(date: NaiveDate) -> Result<()> {
    if !(1..=9999).contains(&date.year()) {
        return Err(Error::Invalid(
            "Date must have a year from 0001 to 9999.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn parse_date(s: &str) -> Result<NaiveDate> {
    if s.len() != 10
        || !s.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return Err(Error::Invalid(format!(
            "expected 'YYYY-MM-DD <text>', got: {s}"
        )));
    }
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| Error::Invalid(format!("{s} is not a real date.")))?;
    validate_date(date)?;
    Ok(date)
}

fn snapshot_count(tx: &mut dyn StorageTransaction, snapshot: Option<u64>) -> Result<u64> {
    let count = tx.entry_count()?;
    let snapshot = snapshot.unwrap_or(count);
    if snapshot > count {
        return Err(Error::FutureSnapshot { snapshot, count });
    }
    Ok(snapshot)
}

fn pending_count(tx: &mut dyn StorageTransaction, count: u64) -> Result<u64> {
    let mut total = 0;
    let mut size = 2;
    while size <= count {
        total += (count / size).saturating_sub(tx.summary_count(size)?);
        let Some(next) = size.checked_mul(2) else {
            break;
        };
        size = next;
    }
    Ok(total)
}

fn view(tx: &mut dyn StorageTransaction, block: Block) -> Result<MemoryView> {
    if block.is_raw() {
        Ok(MemoryView::Raw(
            tx.read_entries(block.lo(), block.hi())?.remove(0),
        ))
    } else {
        Ok(MemoryView::Summary {
            block,
            text: tx.read_summary(block)?,
        })
    }
}

fn summary_present(tx: &mut dyn StorageTransaction, block: Block) -> Result<bool> {
    match tx.read_summary(block) {
        Ok(Some(_)) | Err(Error::CorruptSummary { .. }) => Ok(true),
        Ok(None) => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_valid_summary(tx: &mut dyn StorageTransaction, block: Block) -> Result<Option<String>> {
    match tx.read_summary(block) {
        Ok(Some(text)) if !text.trim().is_empty() => Ok(Some(text)),
        Ok(_) | Err(Error::CorruptSummary { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

fn expand_view(tx: &mut dyn StorageTransaction, block: Block) -> Result<Vec<MemoryView>> {
    if block.is_raw() {
        return Ok(vec![MemoryView::Raw(
            tx.read_entries(block.lo(), block.hi())?.remove(0),
        )]);
    }
    if let Some(text) = read_valid_summary(tx, block)? {
        return Ok(vec![MemoryView::Summary {
            block,
            text: Some(text),
        }]);
    }
    let mut out = Vec::new();
    for half in block.halves()? {
        out.extend(expand_view(tx, half)?);
    }
    Ok(out)
}

fn sources_for_block(
    tx: &mut dyn StorageTransaction,
    block: Block,
    count: u64,
) -> Result<Option<Vec<MemoryView>>> {
    if block.is_raw() || block.hi() > count {
        return Ok(None);
    }
    if block.size() <= RAW_MAX {
        return Ok(Some(
            tx.read_entries(block.lo(), block.hi())?
                .into_iter()
                .map(MemoryView::Raw)
                .collect(),
        ));
    }
    let mut sources = Vec::new();
    for half in block.halves()? {
        let Some(text) = read_valid_summary(tx, half)? else {
            return Ok(None);
        };
        sources.push(MemoryView::Summary {
            block: half,
            text: Some(text),
        });
    }
    Ok(Some(sources))
}

fn scan_due(
    tx: &mut dyn StorageTransaction,
    count: u64,
    config: &Config,
    first_only: bool,
) -> Result<Vec<DueJob>> {
    let mut jobs = Vec::new();
    let mut size = 2;
    while size <= count {
        let mut lo = 0;
        while lo + size <= count {
            let block = Block::new(lo, lo + size)?;
            if read_valid_summary(tx, block)?.is_none()
                && let Some(sources) = sources_for_block(tx, block, count)?
            {
                let notes = tx.read_entries(block.lo(), block.hi())?;
                let job = DueJob {
                    block,
                    max_bytes: config.entry_chars,
                    version: version_for(block, &sources, &notes),
                    sources,
                };
                jobs.push(job);
                if first_only {
                    return Ok(jobs);
                }
            }
            lo += size;
        }
        let Some(next) = size.checked_mul(2) else {
            break;
        };
        size = next;
    }
    Ok(jobs)
}

fn version_for(block: Block, sources: &[MemoryView], notes: &[Memory]) -> String {
    let mut hash = FNV_OFFSET;
    feed(&mut hash, block.to_string().as_bytes());
    for source in sources {
        match source {
            MemoryView::Raw(memory) => {
                feed(&mut hash, b"raw");
                feed(&mut hash, &memory.id.to_le_bytes());
                feed(&mut hash, memory.date.to_string().as_bytes());
                feed(&mut hash, memory.text.as_bytes());
            }
            MemoryView::Summary { block, text } => {
                feed(&mut hash, b"summary");
                feed(&mut hash, block.to_string().as_bytes());
                feed(&mut hash, text.as_deref().unwrap_or("").as_bytes());
            }
        }
    }
    feed(&mut hash, b"notes");
    for memory in notes {
        feed(&mut hash, b"note");
        feed(&mut hash, &memory.id.to_le_bytes());
        feed(&mut hash, memory.date.to_string().as_bytes());
        feed(&mut hash, memory.text.as_bytes());
    }
    format!("{hash:016x}")
}

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn feed(hash: &mut u64, bytes: &[u8]) {
    for byte in (bytes.len() as u64).to_le_bytes() {
        mix(hash, byte);
    }
    for &byte in bytes {
        mix(hash, byte);
    }
}

fn mix(hash: &mut u64, byte: u8) {
    *hash ^= u64::from(byte);
    *hash = hash.wrapping_mul(FNV_PRIME);
}

fn next_request(
    tx: &mut dyn StorageTransaction,
    count: u64,
    config: &Config,
) -> Result<Option<CompressionRequest>> {
    let Some(job) = scan_due(tx, count, config, true)?.into_iter().next() else {
        return Ok(None);
    };
    Ok(Some(CompressionRequest {
        block: job.block,
        sources: job.sources,
        max_bytes: job.max_bytes,
        remaining: pending_count(tx, count)?.saturating_sub(1),
        version: job.version,
    }))
}

fn paginate(entries: Vec<MemoryView>, config: &Config) -> Vec<Vec<MemoryView>> {
    let mut pages = Vec::new();
    let mut page = Vec::new();
    let mut bytes = 0;
    for entry in entries {
        let size = entry.to_string().len() + 1;
        if !page.is_empty()
            && (page.len() >= config.part_lines || size > config.part_chars.saturating_sub(bytes))
        {
            pages.push(std::mem::take(&mut page));
            bytes = 0;
        }
        page.push(entry);
        bytes += size;
    }
    if !page.is_empty() || pages.is_empty() {
        pages.push(page);
    }
    pages
}
