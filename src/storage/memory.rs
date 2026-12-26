use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use crate::{Block, Config, ConfigOverrides, Error, Memory, NewMemory, Result};

use super::{Storage, StorageTransaction, check_level};

/// A thread-safe backend with no filesystem access. Share with `Arc` for one identity.
#[derive(Default)]
pub struct MemoryStorage {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: Vec<Memory>,
    summaries: BTreeMap<u64, Vec<String>>,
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
    Append {
        size: u64,
    },
    Replace {
        size: u64,
        index: usize,
        previous: String,
    },
    Truncate {
        size: u64,
        removed: Vec<String>,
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
                Undo::Append { size } => {
                    self.state.summaries.entry(size).or_default().pop();
                }
                Undo::Replace {
                    size,
                    index,
                    previous,
                } => {
                    if let Some(level) = self.state.summaries.get_mut(&size)
                        && let Some(slot) = level.get_mut(index)
                    {
                        *slot = previous;
                    }
                }
                Undo::Truncate { size, removed } => {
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
    fn summary_count(&mut self, size: u64) -> Result<u64> {
        check_level(size)?;
        Ok(self
            .state
            .summaries
            .get(&size)
            .map_or(0, |v| v.len() as u64))
    }
    fn read_summary(&mut self, block: Block) -> Result<Option<String>> {
        block.require_summary()?;
        let text = self
            .state
            .summaries
            .get(&block.size())
            .and_then(|v| v.get((block.lo() / block.size()) as usize))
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
        let level = self.state.summaries.entry(block.size()).or_default();
        if level.len() as u64 != block.lo() / block.size() {
            return Err(Error::Storage(
                "summary append is not at the next slot".into(),
            ));
        }
        level.push(text.to_owned());
        self.undo.push(Undo::Append { size: block.size() });
        Ok(())
    }
    fn write_summary(&mut self, block: Block, text: &str) -> Result<()> {
        block.require_summary()?;
        let size = block.size();
        let index = (block.lo() / size) as usize;
        let level = self.state.summaries.entry(size).or_default();
        if index > level.len() {
            return Err(Error::Storage(
                "summary write is not at a contiguous slot".into(),
            ));
        }
        if index == level.len() {
            level.push(text.to_owned());
            self.undo.push(Undo::Append { size });
        } else {
            let previous = std::mem::replace(&mut level[index], text.to_owned());
            self.undo.push(Undo::Replace {
                size,
                index,
                previous,
            });
        }
        Ok(())
    }
    fn truncate_summaries(&mut self, size: u64, keep: u64) -> Result<()> {
        check_level(size)?;
        if let Some(level) = self.state.summaries.get_mut(&size)
            && keep < level.len() as u64
        {
            let removed = level.split_off(keep as usize);
            self.undo.push(Undo::Truncate { size, removed });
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
