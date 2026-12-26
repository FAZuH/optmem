//! Read-only reader of the fixed-width format that preceded `optmem.db`, used by
//! migration alone. It never changes `LOG.txt`, `TREE/` or `config`.

use std::fs::File;
use std::fs::OpenOptions;
use std::fs::{self};
use std::path::Path;

use fs2::FileExt;

use crate::Block;
use crate::ConfigKey;
use crate::ConfigOverrides;
use crate::Error;
use crate::Memory;
use crate::Result;
use crate::error::io;
use crate::parse_date;
use crate::storage::check_level;

pub(crate) const LOG_FILE: &str = "LOG.txt";
const LOG_RECORD_BYTES: usize = 320;
const TREE_RECORD_BYTES: usize = 288;

pub(crate) struct OldStore {
    pub entries: Vec<Memory>,
    /// Corrupt records keep their slot as an empty text, which reads as corrupt.
    pub summaries: Vec<(Block, String)>,
    pub config: ConfigOverrides,
    pub warnings: Vec<String>,
}

/// Complete records in `LOG.txt`, or `None` when there is no such file.
pub(crate) fn log_records(root: &Path) -> Result<Option<u64>> {
    let path = root.join(LOG_FILE);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len() / LOG_RECORD_BYTES as u64)),
        Ok(_) => Err(io(
            path,
            std::io::Error::from(std::io::ErrorKind::InvalidData),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(path, e)),
    }
}

/// The advisory lock every old-format writer holds; released when dropped.
pub(crate) fn lock(root: &Path) -> Result<File> {
    let path = root.join(".lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| io(&path, e))?;
    FileExt::lock_exclusive(&lock).map_err(|e| io(&path, e))?;
    Ok(lock)
}

/// Read the whole store, or fail on the first note or setting that cannot be kept.
pub(crate) fn read(root: &Path) -> Result<OldStore> {
    let mut warnings = Vec::new();
    let entries = read_log(root, &mut warnings)?;
    let summaries = read_tree(root, &mut warnings)?;
    let config = read_config(root)?;
    Ok(OldStore {
        entries,
        summaries,
        config,
        warnings,
    })
}

fn read_log(root: &Path, warnings: &mut Vec<String>) -> Result<Vec<Memory>> {
    let path = root.join(LOG_FILE);
    let bytes = fs::read(&path).map_err(|e| io(&path, e))?;
    let (records, torn) = bytes.as_chunks::<LOG_RECORD_BYTES>();
    if !torn.is_empty() {
        // Never acknowledged: the old writer cut it off before its next append.
        warnings.push(format!(
            "Left out an incomplete last record of {} bytes in LOG.txt, from an interrupted write: {}",
            torn.len(),
            String::from_utf8_lossy(torn).trim_end()
        ));
    }
    records
        .iter()
        .zip(0..)
        .map(|(record, id)| parse_entry(id, record))
        .collect()
}

fn parse_entry(id: u64, record: &[u8]) -> Result<Memory> {
    let bad = |reason: String| Error::CorruptLog { id, reason };
    let line = std::str::from_utf8(record)
        .map_err(|e| bad(e.to_string()))?
        .trim_end();
    let mut fields = line.splitn(3, ' ');
    if fields.next() != Some(format!("#{id}").as_str()) {
        return Err(bad("record ID does not match its position".into()));
    }
    let date = parse_date(fields.next().unwrap_or("")).map_err(|e| bad(e.to_string()))?;
    let text = fields
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("missing text".into()))?;
    Ok(Memory {
        id,
        date,
        text: text.into(),
    })
}

fn read_tree(root: &Path, warnings: &mut Vec<String>) -> Result<Vec<(Block, String)>> {
    let tree = root.join("TREE");
    let files = match fs::read_dir(&tree) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(tree, e)),
    };
    let mut levels = Vec::new();
    for file in files {
        let name = file.map_err(|e| io(&tree, e))?.file_name();
        // Only the exact level names were ever read.
        if let Some(size) = name.to_str().and_then(|n| {
            n.parse::<u64>()
                .ok()
                .filter(|size| size.to_string() == n && check_level(*size).is_ok())
        }) {
            levels.push(size);
        }
    }
    levels.sort_unstable();

    let mut summaries = Vec::new();
    for size in levels {
        let path = tree.join(size.to_string());
        let bytes = fs::read(&path).map_err(|e| io(&path, e))?;
        let (records, torn) = bytes.as_chunks::<TREE_RECORD_BYTES>();
        if !torn.is_empty() {
            warnings.push(format!(
                "Left out an incomplete last record of {} bytes in TREE/{size}, from an interrupted write.",
                torn.len()
            ));
        }
        for (record, index) in records.iter().zip(0_u64..) {
            let lo = index
                .checked_mul(size)
                .ok_or_else(|| Error::Storage("summary offset overflow".into()))?;
            let block = Block::new(lo, lo.saturating_add(size))?;
            let text = match std::str::from_utf8(record).map(str::trim_end) {
                Ok("") => Err("blank"),
                Ok(text) => Ok(text),
                Err(_) => Err("not valid UTF-8"),
            };
            let text = text.unwrap_or_else(|reason| {
                warnings.push(format!(
                    "The summary of #{block} is {reason}; it stays marked corrupt. Rebuild it with: memo forget {block}"
                ));
                ""
            });
            summaries.push((block, text.to_owned()));
        }
    }
    Ok(summaries)
}

fn read_config(root: &Path) -> Result<ConfigOverrides> {
    let path = root.join("config");
    let source = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ConfigOverrides::new()),
        Err(e) => return Err(io(&path, e)),
    };
    let mut overrides = ConfigOverrides::new();
    for (index, line) in source.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let where_ =
            |e: Error| Error::Invalid(format!("{} line {}: {e}", path.display(), index + 1));
        let key: ConfigKey = key.trim().parse().map_err(where_)?;
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(where_(Error::Invalid(format!(
                "{key} must be a positive whole number, not '{value}'."
            ))));
        }
        let value = value
            .parse::<usize>()
            .map_err(|_| where_(Error::Invalid(format!("{key} is too large."))))?;
        key.validate(value).map_err(where_)?;
        overrides.insert(key, value);
    }
    Ok(overrides)
}
