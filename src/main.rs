use std::fmt::Write as _;
use std::fs::File;
use std::io::BufReader;
use std::io::Write;
use std::io::{self};
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::Local;
use clap::Parser;
use clap::Subcommand;
use optmem::Block;
use optmem::CompressionRequest;
use optmem::ConfigKey;
use optmem::Error;
use optmem::OptMem;
use optmem::Result;
use optmem::SummaryStatus;
use optmem::Wake;
use optmem::instructions;
use optmem::settings::AppSettings;
use optmem::storage::DATABASE_FILE;
use optmem::storage::SqliteStorage;

#[derive(Parser)]
#[command(
    name = "memo",
    version,
    about = "Permanent, append-only memory for AI agents"
)]
struct Cli {
    /// User config file; defaults to $XDG_CONFIG_HOME/optmem/config.toml
    #[arg(long = "config", global = true, env = "OPTMEM_CONFIG")]
    config_file: Option<PathBuf>,
    /// Override storage_dir from the user config for this command
    #[arg(long, global = true, env = "MEMORY_DIR")]
    memory_dir: Option<PathBuf>,
    /// Named store inside the memory database; omit for the default store
    #[arg(long, global = true, env = "OPTMEM_STORE")]
    store: Option<String>,
    /// Write the markdown memory snapshot here after every update
    #[arg(long, global = true, env = "OPTMEM_INSTRUCTION_PATH")]
    instruction_path: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the memory explicitly and print the agent setup block
    Init,
    /// Read memory, oldest first; continue pages using the printed snapshot
    Wake {
        #[arg(default_value_t = 1)]
        part: usize,
        snapshot: Option<u64>,
    },
    /// Record one UTF-8 line, at most ENTRY_CHARS bytes
    Note { text: String },
    /// Edit a note's text in place, keeping its id and date
    Edit {
        id: u64,
        /// New text; omit with --blank to clear the note
        #[arg(required_unless_present = "blank")]
        text: Option<String>,
        /// Clear the note's text while keeping its id and date
        #[arg(long, conflicts_with = "text")]
        blank: bool,
        /// Drop every summary block covering this note, at all levels
        #[arg(long)]
        drop_summaries: bool,
    },
    /// Show the next compression, or submit a summary for it
    Nap {
        #[arg(requires = "text")]
        block: Option<Block>,
        #[arg(requires = "block")]
        text: Option<String>,
    },
    /// Search the full raw log with a case-insensitive regex
    Recall {
        #[arg(allow_hyphen_values = true)]
        regex: String,
    },
    /// Open an aligned lo-hi block into its two halves
    Zoom { block: Block },
    /// Drop a summary and its dependent suffixes; never edits raw memories
    Forget { block: Block },
    /// Show/edit user settings; storage_dir=PATH or NAME=VALUE; NAME= resets
    Config { changes: Vec<String> },
    /// Bulk append dated lines: YYYY-MM-DD followed by text
    Import { file: PathBuf },
    /// Convert an old-format memory (LOG.txt, TREE/) to optmem.db, keeping the old files
    Migrate,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut output = String::new();
    let result = run(cli, &mut output);
    // Emit acknowledged writes even if generating the following nap prompt fails.
    let mut stdout = io::stdout().lock();
    if let Err(e) = stdout
        .write_all(output.as_bytes())
        .and_then(|_| stdout.flush())
    {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return ExitCode::SUCCESS;
        }
        eprintln!("stdout: {e}");
        return ExitCode::FAILURE;
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn shell_quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-:\\".contains(&b))
    {
        return value.into_owned();
    }
    #[cfg(windows)]
    {
        format!("\"{}\"", value.replace('"', "\\\""))
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn run(cli: Cli, out: &mut String) -> Result<bool> {
    if let Some(store) = &cli.store {
        optmem::store::validate(store)?;
    }
    let settings = AppSettings::load(cli.config_file.clone())?;
    if let Command::Config { changes } = &cli.command {
        let settings = if changes.is_empty() {
            settings
        } else {
            settings.update(changes, cli.memory_dir.as_deref())?
        };
        let dir = settings.storage_dir(cli.memory_dir.as_deref())?;
        let config = settings
            .memory_config_in(&dir, cli.store.as_deref().unwrap_or(""))
            .map_err(|e| recovery(e, &me(&cli, &settings, &dir, None)))?;
        writeln!(
            out,
            "config_file  {}\nstorage_dir  {}",
            settings.path().display(),
            dir.display()
        )
        .unwrap();
        if let Some(store) = &cli.store {
            writeln!(out, "store        {store}").unwrap();
        }
        if let Some(path) = settings.instruction_path(cli.instruction_path.as_deref())? {
            writeln!(out, "instruction  {}", path.display()).unwrap();
        }
        for (key, value) in [
            (ConfigKey::WakeLines, config.wake_lines),
            (ConfigKey::EntryChars, config.entry_chars),
            (ConfigKey::PartChars, config.part_chars),
            (ConfigKey::PartLines, config.part_lines),
        ] {
            writeln!(
                out,
                "{:<12} {value:<7} {}",
                key.to_string().to_ascii_lowercase(),
                key.description()
            )
            .unwrap();
        }
        return Ok(true);
    }
    let dir = settings.storage_dir(cli.memory_dir.as_deref())?;
    let instruction_path = settings.instruction_path(cli.instruction_path.as_deref())?;
    let me = me(&cli, &settings, &dir, instruction_path.as_deref());
    if matches!(cli.command, Command::Migrate) {
        if cli.store.is_some() {
            return Err(Error::Invalid(
                "migrate converts an old memory into the default store; omit --store.".into(),
            ));
        }
        migrate(&dir, &me, out)?;
        return Ok(true);
    }
    let fresh = !dir.is_dir();
    let storage = match (cli.store.as_deref(), matches!(cli.command, Command::Init)) {
        (Some(store), true) => SqliteStorage::initialize_store(&dir, store),
        (Some(store), false) => SqliteStorage::open_store(&dir, store),
        (None, true) => SqliteStorage::initialize(&dir),
        (None, false) => SqliteStorage::open(&dir),
    }
    .map_err(|e| recovery(e, &me))?;
    let config = settings
        .memory_config_in(&dir, cli.store.as_deref().unwrap_or(""))
        .map_err(|e| recovery(e, &me))?;
    let settings = if matches!(cli.command, Command::Init) {
        settings.initialize(&dir, &config)?
    } else {
        settings
    };
    let memory = OptMem::with_config(storage, config)?;
    let refresh = |memory: &OptMem<SqliteStorage>| -> Result<()> {
        match &instruction_path {
            Some(path) => instructions::refresh(memory, path),
            None => Ok(()),
        }
    };
    match cli.command {
        Command::Init => {
            if fresh {
                writeln!(out, "Created {}: this machine's memory.", dir.display()).unwrap();
            } else {
                writeln!(
                    out,
                    "Found {}: {}.",
                    dir.display(),
                    plural(memory.len()?, "memory")
                )
                .unwrap();
            }
            if let Some(store) = &cli.store {
                writeln!(out, "Store: {store}.").unwrap();
            }
            writeln!(
                out,
                "Settings live in {}. Inspect them with memo config.",
                settings.path().display()
            )
            .unwrap();
            if cli.config_file.is_some() {
                writeln!(
                    out,
                    "For this config profile, set OPTMEM_CONFIG={} in your agent's environment.",
                    shell_quote(settings.path())
                )
                .unwrap();
            }
            out.push_str("\nPaste this at the top of your agent's instruction file:\n\n");
            out.push_str(include_str!("setup.md"));
            refresh(&memory)?;
        }
        Command::Note { text } => {
            let entry = memory.note(Local::now().date_naive(), &text)?;
            writeln!(out, "Saved as #{}.", entry.id).unwrap();
            refresh(&memory)?;
            if let Some(request) = memory
                .next_compression(Some(entry.id + 1))
                .map_err(|e| recovery(e, &me))?
            {
                out.push('\n');
                prompt(out, &request, &me);
            }
        }
        Command::Edit {
            id,
            text,
            blank,
            drop_summaries,
        } => {
            let new_text = if blank {
                String::new()
            } else {
                text.expect("clap requires text or --blank")
            };
            let outcome = memory
                .edit(id, &new_text, drop_summaries)
                .map_err(|e| recovery(e, &me))?;
            writeln!(out, "Edited #{}.", outcome.memory.id).unwrap();
            writeln!(out, "{}", outcome.memory).unwrap();
            if outcome.summaries.is_empty() {
                out.push_str("No covering summaries.\n");
            } else {
                out.push_str("Covering summaries:\n");
                for summary in &outcome.summaries {
                    writeln!(out, "#{} {}", summary.block, summary.text).unwrap();
                }
            }
            if drop_summaries {
                if outcome.dropped.is_empty() {
                    out.push_str("No covering summaries were dropped.\n");
                } else {
                    let dropped = outcome
                        .dropped
                        .iter()
                        .map(|block| format!("#{block}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    writeln!(
                        out,
                        "Dropped: {dropped}. The view falls back to notes until they are re-summarized."
                    )
                    .unwrap();
                }
            }
            refresh(&memory)?;
        }
        Command::Nap { block, text } => {
            if let (Some(block), Some(text)) = (block, text) {
                let version = memory
                    .current_version(block)
                    .map_err(|e| recovery(e, &me))?
                    .unwrap_or_default();
                match memory
                    .submit_summary(block, &version, &text)
                    .map_err(|e| recovery(e, &me))?
                {
                    SummaryStatus::Saved => writeln!(out, "{block} saved.").unwrap(),
                    SummaryStatus::AlreadySettled => {
                        writeln!(out, "{block} is already settled.").unwrap()
                    }
                    SummaryStatus::NothingPending => {
                        out.push_str("Nothing left to compress.\n");
                        refresh(&memory)?;
                        return Ok(true);
                    }
                }
                out.push('\n');
            }
            refresh(&memory)?;
            if let Some(request) = memory
                .next_compression(None)
                .map_err(|e| recovery(e, &me))?
            {
                prompt(out, &request, &me);
            } else {
                out.push_str("Nothing left to compress.\n");
            }
        }
        Command::Wake { part, snapshot } => {
            match memory.wake(part, snapshot).map_err(|e| recovery(e, &me))? {
                Wake::NeedsCompression { .. } => {
                    unreachable!("wake expands missing summaries instead of refusing")
                }
                Wake::Ready(page) => {
                    if page.snapshot == 0 {
                        writeln!(
                            out,
                            "No memories yet. Record the first with: {me} note \"<one line>\""
                        )
                        .unwrap();
                    }
                    if page.total_parts > 1 {
                        writeln!(
                            out,
                            "Your memory, part {} of {}, oldest first ({}).",
                            page.part,
                            page.total_parts,
                            plural(page.snapshot, "memory")
                        )
                        .unwrap();
                    }
                    for entry in &page.entries {
                        writeln!(out, "{entry}").unwrap();
                    }
                    if page.part < page.total_parts {
                        writeln!(
                            out,
                            "Not awake yet. Run: {me} wake {} {}",
                            page.part + 1,
                            page.snapshot
                        )
                        .unwrap();
                    } else {
                        out.push_str("You are awake.\n");
                        if let Some(request) = page.next_compression {
                            out.push('\n');
                            prompt(out, &request, &me);
                        }
                    }
                }
            }
        }
        Command::Recall { regex } => {
            let result = memory.recall(&regex)?;
            if result.total_matches == 0 {
                out.push_str("No match.\n");
            } else {
                for entry in &result.entries {
                    writeln!(out, "{entry}").unwrap();
                }
                if (result.entries.len() as u64) < result.total_matches {
                    writeln!(
                        out,
                        "Newest {} of {}. Narrow the regex.",
                        result.entries.len(),
                        plural(result.total_matches, "match")
                    )
                    .unwrap();
                } else {
                    writeln!(out, "{}.", plural(result.total_matches, "match")).unwrap();
                }
            }
        }
        Command::Zoom { block } => {
            for entry in memory.zoom(block).map_err(|e| recovery(e, &me))? {
                writeln!(out, "{entry}").unwrap();
            }
        }
        Command::Forget { block } => {
            let gone = memory.forget(block)?;
            writeln!(
                out,
                "Forgot {}, from {} up. Run: {me} nap",
                plural(gone.len() as u64, "summary"),
                gone[0]
            )
            .unwrap();
            refresh(&memory)?;
        }
        Command::Config { .. } | Command::Migrate => {
            unreachable!("handled without opening storage");
        }
        Command::Import { file } => {
            let source = File::open(&file).map_err(|source| Error::Io { path: file, source })?;
            let result = memory.import(BufReader::new(source))?;
            writeln!(
                out,
                "Imported {}, #{} to #{}.",
                plural(result.count, "memory"),
                result.first_id,
                result.first_id + result.count - 1
            )
            .unwrap();
            if result.pending > 0 {
                writeln!(
                    out,
                    "{} pending. Run: {me} nap",
                    plural(result.pending, "compression")
                )
                .unwrap();
            }
            refresh(&memory)?;
        }
    }
    Ok(true)
}

/// The command to repeat, keeping the flags that selected this memory.
fn me(cli: &Cli, settings: &AppSettings, dir: &Path, instruction_path: Option<&Path>) -> String {
    let mut me = String::from("memo");
    if cli.config_file.is_some() {
        write!(me, " --config {}", shell_quote(settings.path())).unwrap();
    }
    if cli.memory_dir.is_some() {
        write!(me, " --memory-dir {}", shell_quote(dir)).unwrap();
    }
    if let Some(store) = &cli.store {
        write!(me, " --store {}", shell_quote(Path::new(store))).unwrap();
    }
    if let Some(path) = instruction_path {
        write!(me, " --instruction-path {}", shell_quote(path)).unwrap();
    }
    me
}

fn migrate(dir: &Path, me: &str, out: &mut String) -> Result<()> {
    let report = SqliteStorage::migrate(dir).map_err(|e| match e {
        Error::CorruptLog { .. } => Error::Invalid(format!(
            "{e}\nNothing was migrated. Repair that record in {}, then run: {me} migrate",
            dir.join("LOG.txt").display()
        )),
        other => recovery(other, me),
    })?;
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    writeln!(
        out,
        "Migrated {} and {} into {}.\nThe old files are unchanged. Stop every older memo binary: notes it writes now are not read.",
        plural(report.memories, "memory"),
        plural(report.summaries, "summary"),
        dir.join(DATABASE_FILE).display()
    )
    .unwrap();
    Ok(())
}

fn recovery(error: Error, me: &str) -> Error {
    match error {
        Error::MissingStore(dir) => Error::Invalid(format!(
            "No memory at {}.\nTo create one, run: {me} init\nTo use an existing one, point MEMORY_DIR at it.",
            dir.display()
        )),
        Error::Unmigrated(dir) => Error::Invalid(format!(
            "{} holds a memory in the old format (LOG.txt) that is not in {DATABASE_FILE}.\nConvert it with: {me} migrate",
            dir.display()
        )),
        Error::CorruptSummary { block, reason } => Error::Invalid(format!(
            "The summary of #{block} is {reason}. Run: {me} forget {block}"
        )),
        Error::WrongBlock { requested, next } => Error::Invalid(format!(
            "Wrong block: {requested}. Blocks are built in order; the next is {next}. Run: {me} nap"
        )),
        Error::FutureSnapshot { snapshot, count } => Error::Invalid(format!(
            "T={snapshot}, but the log holds {}. Run: {me} wake",
            plural(count, "memory")
        )),
        other => other,
    }
}

fn prompt(out: &mut String, request: &CompressionRequest, me: &str) {
    writeln!(out, "Compress memories #{} into one line of at most {} bytes.\nKeep what has lasting effect, drop what does not. Invent nothing.\n", request.block, request.max_bytes).unwrap();
    for entry in &request.sources {
        writeln!(out, "  {entry}").unwrap();
    }
    out.push('\n');
    if request.remaining > 0 {
        writeln!(
            out,
            "{} after this one.",
            if request.remaining == 1 {
                "1 compression remains".into()
            } else {
                format!("{} compressions remain", request.remaining)
            }
        )
        .unwrap();
    }
    writeln!(out, "Run: {me} nap {} \"<your line>\"", request.block).unwrap();
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 {
        return format!("1 {word}");
    }
    if let Some(stem) = word.strip_suffix('y') {
        format!("{n} {stem}ies")
    } else if word.ends_with(['s', 'h', 'x']) {
        format!("{n} {word}es")
    } else {
        format!("{n} {word}s")
    }
}
