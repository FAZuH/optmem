use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::MutexGuard;

use super::Storage;
use super::StorageTransaction;
use super::check_level;
use crate::Block;
use crate::Config;
use crate::ConfigOverrides;
use crate::Error;
use crate::Memory;
use crate::NewMemory;
use crate::Result;

/// A thread-safe backend with no filesystem access. Share with `Arc` for one identity.
#[derive(Default)]
pub struct MemoryStorage {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: Vec<Memory>,
    summaries: BTreeMap<u64, BTreeMap<u64, String>>,
    config: ConfigOverrides,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

/// How to reverse one write.
enum Undo {
    Entries {
        len: usize,
    },
    EntryText {
        id: u64,
        previous: String,
    },
    SummaryWrite {
        size: u64,
        lo: u64,
        previous: Option<String>,
    },
    SummaryTruncate {
        size: u64,
        removed: BTreeMap<u64, String>,
    },
    Config(ConfigOverrides),
}

struct Transaction<'a> {
    state: MutexGuard<'a, State>,
    undo: Vec<Undo>,
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        while let Some(undo) = self.undo.pop() {
            match undo {
                Undo::Entries { len } => self.state.entries.truncate(len),
                Undo::EntryText { id, previous } => {
                    if let Some(entry) = self.state.entries.get_mut(id as usize) {
                        entry.text = previous;
                    }
                }
                Undo::SummaryWrite { size, lo, previous } => {
                    let level = self.state.summaries.entry(size).or_default();
                    match previous {
                        Some(text) => {
                            level.insert(lo, text);
                        }
                        None => {
                            level.remove(&lo);
                        }
                    }
                }
                Undo::SummaryTruncate { size, removed } => {
                    self.state
                        .summaries
                        .entry(size)
                        .or_default()
                        .extend(removed);
                }
                Undo::Config(config) => self.state.config = config,
            }
        }
    }
}

impl Storage for MemoryStorage {
    fn transaction(&self) -> Result<Box<dyn StorageTransaction + '_>> {
        let state = self
            .state
            .lock()
            .map_err(|_| Error::Storage("in-memory lock poisoned".into()))?;
        Ok(Box::new(Transaction {
            state,
            undo: Vec::new(),
        }))
    }
}

impl StorageTransaction for Transaction<'_> {
    fn entry_count(&mut self) -> Result<u64> {
        Ok(self.state.entries.len() as u64)
    }
    fn read_entries(&mut self, lo: u64, hi: u64) -> Result<Vec<Memory>> {
        if lo > hi || hi > self.state.entries.len() as u64 {
            return Err(Error::Invalid("Entry range is beyond the memory.".into()));
        }
        Ok(self.state.entries[lo as usize..hi as usize].to_vec())
    }
    fn append_entries(&mut self, entries: &[NewMemory]) -> Result<u64> {
        let len = self.state.entries.len();
        let base = len as u64;
        self.undo.push(Undo::Entries { len });
        self.state
            .entries
            .extend(entries.iter().enumerate().map(|(i, e)| Memory {
                id: base + i as u64,
                date: e.date,
                text: e.text.clone(),
            }));
        Ok(base)
    }
    fn update_entry_text(&mut self, id: u64, text: &str) -> Result<()> {
        let entry = self
            .state
            .entries
            .get_mut(id as usize)
            .ok_or_else(|| Error::CorruptLog {
                id,
                reason: "missing".into(),
            })?;
        let previous = std::mem::replace(&mut entry.text, text.to_owned());
        self.undo.push(Undo::EntryText { id, previous });
        Ok(())
    }
    fn summary_count(&mut self, size: u64) -> Result<u64> {
        check_level(size)?;
        Ok(self
            .state
            .summaries
            .get(&size)
            .map_or(0, |level| level.len() as u64))
    }
    fn summaries_from(&mut self, size: u64, from: u64) -> Result<Vec<Block>> {
        check_level(size)?;
        let Some(level) = self.state.summaries.get(&size) else {
            return Ok(Vec::new());
        };
        let mut blocks = Vec::new();
        for (&lo, _) in level.range(from..) {
            blocks.push(Block::new(lo, lo + size)?);
        }
        Ok(blocks)
    }
    fn read_summary(&mut self, block: Block) -> Result<Option<String>> {
        block.require_summary()?;
        let text = self
            .state
            .summaries
            .get(&block.size())
            .and_then(|level| level.get(&block.lo()))
            .cloned();
        match text {
            Some(text) if text.trim().is_empty() => Err(Error::CorruptSummary {
                block,
                reason: "blank".into(),
            }),
            other => Ok(other),
        }
    }
    fn append_summary(&mut self, block: Block, text: &str) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let last = self
            .state
            .summaries
            .get(&size)
            .and_then(|level| level.keys().next_back())
            .copied();
        let expected = last.map_or(Some(0), |lo| lo.checked_add(size));
        if Some(block.lo()) != expected {
            return Err(Error::Storage(
                "summary append is not at the next slot".into(),
            ));
        }
        let lo = block.lo();
        let previous = self
            .state
            .summaries
            .entry(size)
            .or_default()
            .insert(lo, text.to_owned());
        self.undo.push(Undo::SummaryWrite { size, lo, previous });
        Ok(())
    }
    fn write_summary(&mut self, block: Block, text: &str) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let lo = block.lo();
        let high_water = self
            .state
            .summaries
            .get(&size)
            .and_then(|level| level.keys().next_back())
            .map_or(0, |last| last / size + 1);
        if lo / size > high_water {
            return Err(Error::Storage(
                "summary write is not at a contiguous slot".into(),
            ));
        }
        let previous = self
            .state
            .summaries
            .entry(size)
            .or_default()
            .insert(lo, text.to_owned());
        self.undo.push(Undo::SummaryWrite { size, lo, previous });
        Ok(())
    }
    fn delete_summary(&mut self, block: Block) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let lo = block.lo();
        if let Some(level) = self.state.summaries.get_mut(&size)
            && let Some(previous) = level.remove(&lo)
        {
            self.undo.push(Undo::SummaryWrite {
                size,
                lo,
                previous: Some(previous),
            });
        }
        Ok(())
    }
    fn truncate_summaries(&mut self, size: u64, keep: u64) -> Result<()> {
        check_level(size)?;
        let from = keep.saturating_mul(size);
        if let Some(level) = self.state.summaries.get_mut(&size) {
            let removed = level.split_off(&from);
            if !removed.is_empty() {
                self.undo.push(Undo::SummaryTruncate { size, removed });
            }
        }
        Ok(())
    }
    fn read_config(&mut self) -> Result<ConfigOverrides> {
        Ok(self.state.config.clone())
    }
    fn write_config(&mut self, overrides: &ConfigOverrides) -> Result<()> {
        Config::from_overrides(overrides)?;
        let previous = std::mem::replace(&mut self.state.config, overrides.clone());
        self.undo.push(Undo::Config(previous));
        Ok(())
    }
    fn commit(mut self: Box<Self>) -> Result<()> {
        self.undo.clear();
        Ok(())
    }
}
