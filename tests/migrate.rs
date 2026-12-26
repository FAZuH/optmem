use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

use fs2::FileExt;
use optmem::Block;
use optmem::ConfigKey;
use optmem::Error;
use optmem::OptMem;
use optmem::storage::DATABASE_FILE;
use optmem::storage::SqliteStorage;

fn block(id: &str) -> Block {
    id.parse().unwrap()
}

fn record(text: &str, width: usize) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(width - 1, b' ');
    bytes.push(b'\n');
    bytes
}

fn note(line: &str) -> Vec<u8> {
    record(line, 320)
}

fn summary(text: &str) -> Vec<u8> {
    record(text, 288)
}

const NOTES: [&str; 4] = [
    "#0 2026-10-01 reunião com João",
    "#1 2026-10-01 the build uses Rust",
    "#2 2026-10-02 deploys happen on Fridays",
    "#3 2026-10-07 emoji survive 🦀",
];

/// An old-format store: four notes, three summaries, a local config, the lock
/// file and a file that is none of OptMem's business.
fn old_store(dir: &Path) {
    fs::create_dir_all(dir.join("TREE")).unwrap();
    fs::write(dir.join("LOG.txt"), NOTES.map(note).concat()).unwrap();
    fs::write(
        dir.join("TREE/2"),
        [summary("meeting and build"), summary("deploys and crabs")].concat(),
    )
    .unwrap();
    fs::write(dir.join("TREE/4"), summary("the whole week")).unwrap();
    fs::write(
        dir.join("config"),
        "# OptMem sizes.\nWAKE_LINES = 2 # budget\n# ENTRY_CHARS = 280\n",
    )
    .unwrap();
    fs::write(dir.join(".lock"), "").unwrap();
    fs::write(dir.join("notes-to-self.md"), "keep me\n").unwrap();
}

/// Every file in the store except the new database and its side files.
fn old_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if !path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(DATABASE_FILE)
            {
                files.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn open(dir: &Path) -> OptMem<SqliteStorage> {
    OptMem::new(SqliteStorage::open(dir).unwrap())
}

fn all_lines(memory: &OptMem<SqliteStorage>) -> Vec<String> {
    memory
        .recall("")
        .unwrap()
        .entries
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn migration_keeps_ids_dates_text_summaries_and_sizes() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());

    let report = SqliteStorage::migrate(temp.path()).unwrap();

    assert_eq!((report.memories, report.summaries), (4, 3));
    assert_eq!(report.warnings, Vec::<String>::new());
    let memory = open(temp.path());
    assert_eq!(all_lines(&memory), NOTES);
    let zoom = |id| {
        memory
            .zoom(block(id))
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        zoom("0-3"),
        ["#0-1 meeting and build", "#2-3 deploys and crabs"]
    );
    assert_eq!(zoom("0-7"), ["#0-3 the whole week"]);
    assert_eq!(
        memory.config_overrides().unwrap(),
        BTreeMap::from([(ConfigKey::WakeLines, 2)])
    );
    assert_eq!(memory.pending_count(None).unwrap(), 0);
}

#[test]
fn migration_leaves_every_old_file_byte_identical() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    let before = old_files(temp.path());

    SqliteStorage::migrate(temp.path()).unwrap();
    let memory = open(temp.path());
    memory
        .note(
            chrono::NaiveDate::from_ymd_opt(2026, 10, 8).unwrap(),
            "written after migrating",
        )
        .unwrap();
    memory.forget(block("0-1")).unwrap();

    assert_eq!(old_files(temp.path()), before);
}

#[test]
fn migration_refuses_a_database_that_holds_data() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    SqliteStorage::migrate(temp.path()).unwrap();
    open(temp.path()).forget(block("0-1")).unwrap();

    let error = SqliteStorage::migrate(temp.path()).unwrap_err().to_string();

    assert!(error.contains("already holds data"), "{error}");
    assert_eq!(all_lines(&open(temp.path())), NOTES);
    assert_eq!(open(temp.path()).pending_count(None).unwrap(), 3);
}

#[test]
fn migration_without_a_log_creates_nothing() {
    let temp = tempfile::tempdir().unwrap();

    let error = SqliteStorage::migrate(temp.path()).unwrap_err().to_string();

    assert!(error.contains("LOG.txt"), "{error}");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn torn_trailing_log_record_is_left_out_and_reported() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    let log = [NOTES.map(note).concat(), b"#4 2026-10-08 half wri".to_vec()].concat();
    fs::write(temp.path().join("LOG.txt"), &log).unwrap();

    let report = SqliteStorage::migrate(temp.path()).unwrap();

    assert_eq!(report.memories, 4);
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("half wri"), "{report:?}");
    assert_eq!(all_lines(&open(temp.path())), NOTES);
    assert_eq!(fs::read(temp.path().join("LOG.txt")).unwrap(), log);
}

#[test]
fn torn_trailing_summary_record_is_left_out_and_reported() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    let level = [summary("meeting and build"), b"deploys a".to_vec()].concat();
    fs::write(temp.path().join("TREE/2"), &level).unwrap();
    fs::remove_file(temp.path().join("TREE/4")).unwrap();

    let report = SqliteStorage::migrate(temp.path()).unwrap();

    assert_eq!(report.summaries, 1);
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("TREE/2"), "{report:?}");
    assert_eq!(
        open(temp.path())
            .next_compression(None)
            .unwrap()
            .unwrap()
            .block,
        block("2-3")
    );
    assert_eq!(fs::read(temp.path().join("TREE/2")).unwrap(), level);
}

#[test]
fn corrupt_log_record_migrates_nothing() {
    let cases: [(&str, Vec<u8>); 5] = [
        ("wrong id", note("#7 2026-10-01 misplaced")),
        ("bad date", note("#1 2026-13-99 impossible")),
        ("no text", note("#1 2026-10-01")),
        ("blank", note("")),
        ("not UTF-8", {
            let mut bytes = note("#1 2026-10-01 caf");
            bytes[18] = 0xff;
            bytes
        }),
    ];
    for (case, bad) in cases {
        let temp = tempfile::tempdir().unwrap();
        old_store(temp.path());
        let log = [note(NOTES[0]), bad, note(NOTES[2])].concat();
        fs::write(temp.path().join("LOG.txt"), log).unwrap();
        let before = old_files(temp.path());

        let result = SqliteStorage::migrate(temp.path());

        assert!(
            matches!(result, Err(Error::CorruptLog { id: 1, .. })),
            "{case}: {result:?}"
        );
        assert!(!temp.path().join(DATABASE_FILE).exists(), "{case}");
        assert_eq!(old_files(temp.path()), before, "{case}");
    }
}

#[test]
fn corrupt_summary_records_are_carried_over_and_stay_repairable() {
    let mut not_utf8 = summary("meeting");
    not_utf8[0] = 0xff;
    for (case, bad) in [("blank", summary("")), ("not UTF-8", not_utf8)] {
        let temp = tempfile::tempdir().unwrap();
        old_store(temp.path());
        fs::write(
            temp.path().join("TREE/2"),
            [bad, summary("deploys and crabs")].concat(),
        )
        .unwrap();

        let report = SqliteStorage::migrate(temp.path()).unwrap();

        assert_eq!(report.summaries, 3, "{case}");
        assert_eq!(report.warnings.len(), 1, "{case}");
        assert!(report.warnings[0].contains("0-1"), "{case}: {report:?}");
        let memory = open(temp.path());
        assert!(
            matches!(
                memory.zoom(block("0-3")),
                Err(Error::CorruptSummary { block: b, .. }) if b == block("0-1")
            ),
            "{case}"
        );
        assert_eq!(memory.forget(block("0-1")).unwrap().len(), 3, "{case}");
        assert_eq!(memory.pending_count(None).unwrap(), 3, "{case}");
    }
}

#[test]
fn unreadable_local_config_migrates_nothing() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    fs::write(temp.path().join("config"), "WAKE_LNES=100\n").unwrap();

    let error = SqliteStorage::migrate(temp.path()).unwrap_err().to_string();

    assert!(error.contains("config line 1"), "{error}");
    assert!(!temp.path().join(DATABASE_FILE).exists());
}

#[test]
fn a_write_failing_midway_migrates_nothing_and_the_store_stays_refused() {
    let temp = tempfile::tempdir().unwrap();
    drop(SqliteStorage::initialize(temp.path()).unwrap());
    old_store(temp.path());
    let database = rusqlite::Connection::open(temp.path().join(DATABASE_FILE)).unwrap();
    database
        .execute_batch(
            // The last row a migration writes, so everything before it must be undone.
            "CREATE TRIGGER fail BEFORE INSERT ON migrated
             BEGIN SELECT RAISE(ABORT, 'disk on fire'); END;",
        )
        .unwrap();

    let error = SqliteStorage::migrate(temp.path()).unwrap_err().to_string();

    assert!(error.contains("disk on fire"), "{error}");
    let rows: i64 = database
        .query_row(
            "SELECT (SELECT COUNT(*) FROM notes) + (SELECT COUNT(*) FROM summaries)
                  + (SELECT COUNT(*) FROM config)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    assert!(matches!(
        SqliteStorage::open(temp.path()),
        Err(Error::Unmigrated(_))
    ));
}

#[test]
fn an_unmigrated_directory_is_refused_and_no_database_appears() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    let before = old_files(temp.path());

    for result in [
        SqliteStorage::open(temp.path()),
        SqliteStorage::initialize(temp.path()),
    ] {
        let error = result.expect_err("refused");
        assert!(matches!(error, Error::Unmigrated(_)), "{error}");
        assert!(error.to_string().contains("memo migrate"), "{error}");
    }
    assert!(!temp.path().join(DATABASE_FILE).exists());
    assert_eq!(old_files(temp.path()), before);
}

#[test]
fn an_empty_log_is_still_an_unmigrated_store() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("LOG.txt"), "").unwrap();
    assert!(matches!(
        SqliteStorage::initialize(temp.path()),
        Err(Error::Unmigrated(_))
    ));

    let report = SqliteStorage::migrate(temp.path()).unwrap();

    assert_eq!((report.memories, report.summaries), (0, 0));
    assert_eq!(open(temp.path()).len().unwrap(), 0);
}

#[test]
fn a_database_left_without_a_schema_is_not_taken_for_an_empty_store() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    fs::write(temp.path().join(DATABASE_FILE), "").unwrap();

    assert!(matches!(
        SqliteStorage::open(temp.path()),
        Err(Error::Unmigrated(_))
    ));
    assert!(matches!(
        SqliteStorage::initialize(temp.path()),
        Err(Error::Unmigrated(_))
    ));
    SqliteStorage::migrate(temp.path()).unwrap();
    assert_eq!(all_lines(&open(temp.path())), NOTES);
}

#[test]
fn an_empty_database_beside_old_notes_is_not_taken_for_an_empty_store() {
    let temp = tempfile::tempdir().unwrap();
    drop(SqliteStorage::initialize(temp.path()).unwrap());
    old_store(temp.path());

    assert!(matches!(
        SqliteStorage::open(temp.path()),
        Err(Error::Unmigrated(_))
    ));
    SqliteStorage::migrate(temp.path()).unwrap();
    assert_eq!(all_lines(&open(temp.path())), NOTES);
}

#[test]
fn migration_waits_for_an_old_writer_holding_the_lock() {
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    let lock = fs::File::open(temp.path().join(".lock")).unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    let dir = temp.path().to_path_buf();

    let migration = std::thread::spawn(move || SqliteStorage::migrate(&dir).unwrap());
    std::thread::sleep(Duration::from_millis(200));
    assert!(!migration.is_finished());
    FileExt::unlock(&lock).unwrap();

    assert_eq!(migration.join().unwrap().memories, 4);
}

#[cfg(unix)]
#[test]
fn the_database_is_no_more_readable_than_the_log() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    old_store(temp.path());
    fs::set_permissions(
        temp.path().join("LOG.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    SqliteStorage::migrate(temp.path()).unwrap();

    assert_eq!(
        fs::metadata(temp.path().join(DATABASE_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

fn memo(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memo"))
        .env("HOME", home)
        .env_remove("OPTMEM_CONFIG")
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_STORE")
        .env_remove("OPTMEM_INSTRUCTION_PATH")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .args(args)
        .output()
        .unwrap()
}
fn stdout(result: &Output) -> String {
    String::from_utf8(result.stdout.clone()).unwrap()
}
fn stderr(result: &Output) -> String {
    String::from_utf8(result.stderr.clone()).unwrap()
}

#[test]
fn every_memory_command_refuses_an_unmigrated_store_and_names_migrate() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    old_store(&dir);
    let flag = dir.to_str().unwrap();
    let before = old_files(&dir);
    let source = temp.path().join("seed.txt");
    fs::write(&source, "2026-10-08 seed\n").unwrap();

    for args in [
        &["init"][..],
        &["wake"],
        &["note", "new fact"],
        &["nap"],
        &["recall", "Rust"],
        &["zoom", "0-3"],
        &["forget", "0-1"],
        &["import", source.to_str().unwrap()],
        &["config"],
    ] {
        let mut full = vec!["--memory-dir", flag];
        full.extend(args);
        let result = memo(temp.path(), &full);
        assert!(!result.status.success(), "{args:?}");
        assert!(
            stderr(&result).contains(&format!("memo --memory-dir {flag} migrate"))
                || stderr(&result).contains("memo migrate"),
            "{args:?}: {}",
            stderr(&result)
        );
        assert!(!dir.join(DATABASE_FILE).exists(), "{args:?}");
    }
    assert_eq!(old_files(&dir), before);
    assert!(!temp.path().join(".config").exists());
}

#[test]
fn a_legacy_default_store_is_migrated_and_woken_with_its_own_sizes() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".optmem/memory");
    old_store(&dir);

    let migrated = memo(home.path(), &["migrate"]);

    assert!(migrated.status.success(), "{}", stderr(&migrated));
    assert!(
        stdout(&migrated).contains("4 memories and 3 summaries"),
        "{}",
        stdout(&migrated)
    );
    assert!(!home.path().join(".local/share/optmem").exists());
    // WAKE_LINES=2 from the old local config still applies.
    let wake = memo(home.path(), &["wake"]);
    assert!(wake.status.success(), "{}", stderr(&wake));
    assert_eq!(
        stdout(&wake),
        "#0-1 meeting and build\n#2-3 deploys and crabs\nYou are awake.\n"
    );
    assert_eq!(stderr(&wake), "");
}

#[test]
fn notes_added_to_the_old_log_after_migrating_are_warned_about() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    old_store(&dir);
    let flag = dir.to_str().unwrap();
    assert!(
        memo(temp.path(), &["--memory-dir", flag, "migrate"])
            .status
            .success()
    );
    let quiet = memo(temp.path(), &["--memory-dir", flag, "recall", "Rust"]);
    assert_eq!(stderr(&quiet), "");
    let mut log = fs::read(dir.join("LOG.txt")).unwrap();
    log.extend(note("#4 2026-10-08 written by an old binary"));
    fs::write(dir.join("LOG.txt"), log).unwrap();

    let warned = memo(temp.path(), &["--memory-dir", flag, "recall", "Rust"]);

    assert!(warned.status.success());
    assert!(stdout(&warned).contains("1 match."));
    assert!(
        stderr(&warned).contains("1 note") && stderr(&warned).contains("LOG.txt"),
        "{}",
        stderr(&warned)
    );
}
