use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use optmem::Block;
use optmem::ConfigKey;
use optmem::ConfigOverrides;
use optmem::Error;
use optmem::NewMemory;
use optmem::OptMem;
use optmem::storage::DATABASE_FILE;
use optmem::storage::MemoryStorage;
use optmem::storage::SqliteStorage;
use optmem::storage::Storage;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 7).unwrap()
}
fn block(id: &str) -> Block {
    id.parse().unwrap()
}
fn entry(text: &str) -> NewMemory {
    NewMemory {
        date: day(),
        text: text.into(),
    }
}
fn store(dir: &Path) -> OptMem<SqliteStorage> {
    OptMem::new(SqliteStorage::initialize(dir).unwrap())
}
/// A second, independent connection for inspecting or damaging the database.
fn database(dir: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join(DATABASE_FILE)).unwrap()
}
fn settle(memory: &OptMem<SqliteStorage>) {
    while let Some(request) = memory.next_compression(None).unwrap() {
        memory
            .submit_summary(request.block, &request.version, "settled")
            .unwrap();
    }
}

#[test]
fn missing_identity_is_not_silently_created() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("typo");

    assert!(matches!(
        SqliteStorage::open(&missing),
        Err(Error::MissingStore(_))
    ));
    assert!(matches!(
        SqliteStorage::open(temp.path()),
        Err(Error::MissingStore(_))
    ));

    assert!(!missing.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn notes_summaries_and_sizes_survive_reopening() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    memory.note(day(), "reunião com João").unwrap();
    memory.note(day(), "second note").unwrap();
    let version = memory.current_version(block("0-1")).unwrap().unwrap();
    memory
        .submit_summary(block("0-1"), &version, "summary of both")
        .unwrap();
    memory
        .configure(&[(ConfigKey::WakeLines, Some(7))])
        .unwrap();
    drop(memory);

    let reopened = OptMem::new(SqliteStorage::open(temp.path()).unwrap());

    assert_eq!(
        reopened.recall("João").unwrap().entries[0].to_string(),
        "#0 2026-10-07 reunião com João"
    );
    assert_eq!(
        reopened.zoom(block("0-3")).unwrap()[0].to_string(),
        "#0-1 summary of both"
    );
    assert_eq!(reopened.config().unwrap().wake_lines, 7);
    let mode: String = database(temp.path())
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn init_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    memory.note(day(), "kept").unwrap();

    SqliteStorage::initialize(temp.path()).unwrap();

    assert_eq!(memory.len().unwrap(), 1);
}

fn write_everything_without_commit(storage: &dyn Storage) {
    let mut tx = storage.transaction().unwrap();
    tx.append_entries(&[entry("one"), entry("two")]).unwrap();
    tx.append_summary(block("0-1"), "both").unwrap();
    tx.write_config(&ConfigOverrides::from([(ConfigKey::WakeLines, 3)]))
        .unwrap();
    assert_eq!(tx.entry_count().unwrap(), 2);
}

fn assert_untouched_after_drop(storage: &dyn Storage) {
    {
        let mut tx = storage.transaction().unwrap();
        tx.append_entries(&[entry("first"), entry("second")])
            .unwrap();
        tx.append_summary(block("0-1"), "committed").unwrap();
        tx.commit().unwrap();
    }
    {
        let mut tx = storage.transaction().unwrap();
        tx.truncate_summaries(2, 0).unwrap();
        tx.append_entries(&[entry("third"), entry("fourth")])
            .unwrap();
        tx.append_summary(block("0-1"), "replaced").unwrap();
        tx.append_summary(block("2-3"), "new").unwrap();
        tx.write_config(&ConfigOverrides::from([(ConfigKey::WakeLines, 3)]))
            .unwrap();
    }

    let mut tx = storage.transaction().unwrap();
    assert_eq!(tx.entry_count().unwrap(), 2);
    assert_eq!(tx.summary_count(2).unwrap(), 1);
    assert_eq!(tx.read_summary(block("0-1")).unwrap().unwrap(), "committed");
    assert_eq!(tx.read_config().unwrap(), ConfigOverrides::new());
}

#[test]
fn an_uncommitted_write_leaves_nothing_in_the_database() {
    let temp = tempfile::tempdir().unwrap();
    let storage = SqliteStorage::initialize(temp.path()).unwrap();
    write_everything_without_commit(&storage);
    drop(storage);

    let memory = OptMem::new(SqliteStorage::open(temp.path()).unwrap());

    assert_eq!(memory.len().unwrap(), 0);
    assert_eq!(memory.config_overrides().unwrap(), ConfigOverrides::new());
}

#[test]
fn dropping_without_commit_rolls_back_every_kind_of_write() {
    let temp = tempfile::tempdir().unwrap();
    assert_untouched_after_drop(&SqliteStorage::initialize(temp.path()).unwrap());
    assert_untouched_after_drop(&MemoryStorage::new());
}

fn fail_on_note(dir: &Path, action: &str) {
    database(dir)
        .execute_batch(&format!(
            "CREATE TRIGGER fail BEFORE INSERT ON notes WHEN new.text = 'boom'
             BEGIN SELECT RAISE({action}, 'disk on fire'); END;"
        ))
        .unwrap();
}

#[test]
fn an_import_failing_midway_leaves_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    memory.note(day(), "before the import").unwrap();
    fail_on_note(temp.path(), "ABORT");

    let error = memory
        .import(Cursor::new(
            "2026-10-07 one\n2026-10-07 two\n2026-10-07 boom\n",
        ))
        .unwrap_err()
        .to_string();

    assert!(error.contains("disk on fire"), "{error}");
    assert_eq!(memory.len().unwrap(), 1);
}

#[test]
fn a_transaction_with_a_failed_write_cannot_commit_part_of_it() {
    // ABORT keeps the SQL transaction open; ROLLBACK ends it underneath us, after
    // which a naive writer would persist each later statement on its own.
    for action in ["ABORT", "ROLLBACK"] {
        let temp = tempfile::tempdir().unwrap();
        let storage = SqliteStorage::initialize(temp.path()).unwrap();
        fail_on_note(temp.path(), action);
        let mut tx = storage.transaction().unwrap();
        tx.append_entries(&[entry("one")]).unwrap();
        assert!(tx.append_entries(&[entry("two"), entry("boom")]).is_err());

        let later = tx.append_entries(&[entry("three")]);
        let committed = tx.commit();

        assert!(committed.is_err(), "{action}: {later:?}");
        assert_eq!(OptMem::new(storage).len().unwrap(), 0, "{action}");
    }
}

#[test]
fn a_busy_database_is_waited_for() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    let other = database(temp.path());
    other.execute_batch("BEGIN IMMEDIATE").unwrap();

    std::thread::scope(|scope| {
        let note = scope.spawn(|| memory.note(day(), "waited my turn"));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!note.is_finished());
        other.execute_batch("COMMIT").unwrap();
        assert_eq!(note.join().unwrap().unwrap().id, 0);
    });
}

#[test]
fn separate_handles_serialize_and_keep_ids_contiguous() {
    let temp = tempfile::tempdir().unwrap();
    drop(store(temp.path()));

    std::thread::scope(|scope| {
        for writer in 0..8 {
            let dir = temp.path();
            scope.spawn(move || {
                let memory = OptMem::new(SqliteStorage::open(dir).unwrap());
                for i in 0..10 {
                    memory.note(day(), &format!("writer {writer} {i}")).unwrap();
                }
            });
        }
    });

    let ids: Vec<_> = store(temp.path())
        .recall("writer")
        .unwrap()
        .entries
        .iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids, (0..80).collect::<Vec<_>>());
}

#[test]
fn forget_never_touches_notes() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for i in 0..8 {
        memory.note(day(), &format!("item {i}")).unwrap();
    }
    settle(&memory);
    let notes = memory.recall("").unwrap();

    memory.forget(block("2-3")).unwrap();

    assert_eq!(memory.recall("").unwrap(), notes);
    let mut tx = memory.storage().transaction().unwrap();
    assert_eq!(
        [2, 4, 8].map(|size| tx.summary_count(size).unwrap()),
        [1, 0, 0]
    );
}

#[test]
fn a_blank_summary_expands_to_its_notes_and_can_be_rebuilt() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for i in 0..4 {
        memory.note(day(), &format!("item {i}")).unwrap();
    }
    settle(&memory);
    memory
        .configure(&[(ConfigKey::WakeLines, Some(2))])
        .unwrap();
    database(temp.path())
        .execute(
            "UPDATE summaries SET text = '  ' WHERE size = 2 AND lo = 0",
            [],
        )
        .unwrap();

    let view = memory.view(None).unwrap();
    assert!(view.contains("item 0") && view.contains("item 1"));
    assert!(!view.contains("not compressed yet"));
    assert!(matches!(
        memory.wake(1, None).unwrap(),
        optmem::Wake::Ready(_)
    ));
    assert!(matches!(
        memory.zoom(block("0-3")),
        Err(Error::CorruptSummary { block: b, .. }) if b == block("0-1")
    ));
    let job = memory
        .due_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.block == block("0-1"))
        .unwrap();
    assert_eq!(
        memory
            .submit_summary(block("0-1"), &job.version, "rebuilt pair")
            .unwrap(),
        optmem::SummaryStatus::Saved
    );
    assert!(matches!(
        memory.wake(1, None).unwrap(),
        optmem::Wake::Ready(_)
    ));
}

#[test]
fn a_missing_note_is_reported_as_corrupt() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for text in ["one", "two", "three"] {
        memory.note(day(), text).unwrap();
    }
    database(temp.path())
        .execute("DELETE FROM notes WHERE id = 1", [])
        .unwrap();

    assert!(matches!(
        memory.recall(""),
        Err(Error::CorruptLog { id: 1, .. })
    ));
}

#[test]
fn corrupt_half_is_listed_for_rebuilding_instead_of_blocking_large_summaries() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for i in 0..32 {
        memory.note(day(), &format!("item {i}")).unwrap();
    }
    while memory.next_compression(None).unwrap().unwrap().block != block("0-31") {
        let request = memory.next_compression(None).unwrap().unwrap();
        memory
            .submit_summary(request.block, &request.version, "settled")
            .unwrap();
    }
    database(temp.path())
        .execute("UPDATE summaries SET text = '' WHERE size = 16", [])
        .unwrap();

    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("0-15"));
    let jobs = memory.due_jobs().unwrap();
    assert!(jobs.iter().all(|job| job.block != block("0-31")));
    assert!(matches!(
        memory.submit_summary(block("0-31"), "wrong", "bad parent"),
        Err(Error::WrongBlock { .. })
    ));
    let mut tx = memory.storage().transaction().unwrap();
    assert_eq!(tx.summary_count(32).unwrap(), 0);
}

#[test]
fn stale_version_after_source_change_is_refused_in_the_write_transaction() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for i in 0..4 {
        memory.note(day(), &format!("item {i}")).unwrap();
    }
    let job = memory
        .due_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.block == block("0-1"))
        .unwrap();
    database(temp.path())
        .execute("UPDATE notes SET text = 'edited item' WHERE id = 0", [])
        .unwrap();

    let error = memory
        .submit_summary(block("0-1"), &job.version, "stale summary")
        .unwrap_err();

    assert!(matches!(error, Error::StaleVersion { .. }), "{error:?}");
    let mut tx = memory.storage().transaction().unwrap();
    assert!(tx.read_summary(block("0-1")).unwrap().is_none());
}

#[test]
fn stale_version_after_forget_and_rebuild_is_refused_from_another_connection() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    for i in 0..32 {
        memory.note(day(), &format!("item {i}")).unwrap();
    }
    while memory.next_compression(None).unwrap().unwrap().block != block("0-31") {
        let request = memory.next_compression(None).unwrap().unwrap();
        memory
            .submit_summary(request.block, &request.version, "settled")
            .unwrap();
    }
    let job = memory
        .due_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.block == block("0-31"))
        .unwrap();
    let other = OptMem::new(SqliteStorage::open(temp.path()).unwrap());
    other.forget(block("16-31")).unwrap();
    let rebuilt = other
        .due_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.block == block("16-31"))
        .unwrap();
    other
        .submit_summary(block("16-31"), &rebuilt.version, "different second half")
        .unwrap();

    let error = memory
        .submit_summary(block("0-31"), &job.version, "stale parent")
        .unwrap_err();

    assert!(matches!(error, Error::StaleVersion { .. }), "{error:?}");
    let mut tx = memory.storage().transaction().unwrap();
    assert_eq!(tx.summary_count(32).unwrap(), 0);
}

#[test]
fn bad_stored_config_names_the_database_and_blocks_writes() {
    let temp = tempfile::tempdir().unwrap();
    let memory = store(temp.path());
    database(temp.path())
        .execute(
            "INSERT INTO config (store, name, value) VALUES ('', 'ENTRY_CHARS', 999)",
            [],
        )
        .unwrap();

    let error = memory.config().unwrap_err().to_string();

    assert!(error.contains(DATABASE_FILE), "{error}");
    assert!(memory.note(day(), "test").is_err());
    assert_eq!(memory.len().unwrap(), 0);
}

#[test]
fn backend_rejects_overwrite_and_skipped_summary_slots() {
    let temp = tempfile::tempdir().unwrap();
    let storage = SqliteStorage::initialize(temp.path()).unwrap();
    let mut tx = storage.transaction().unwrap();
    assert!(tx.append_summary(block("2-3"), "skip").is_err());
    drop(tx);
    let mut tx = storage.transaction().unwrap();
    tx.append_summary(block("0-1"), "original").unwrap();
    assert!(tx.append_summary(block("0-1"), "overwrite").is_err());
    assert_eq!(tx.read_summary(block("0-1")).unwrap().unwrap(), "original");
}

#[test]
fn named_stores_share_a_database_but_keep_rows_and_config_separate() {
    let temp = tempfile::tempdir().unwrap();
    let default = store(temp.path());
    for i in 0..4 {
        default.note(day(), &format!("default {i}")).unwrap();
    }
    settle(&default);

    let work = OptMem::new(SqliteStorage::open_store(temp.path(), "team/work").unwrap());
    assert!(work.is_empty().unwrap());
    assert_eq!(work.note(day(), "work first").unwrap().id, 0);
    for i in 1..4 {
        work.note(day(), &format!("work {i}")).unwrap();
    }
    settle(&work);
    work.configure(&[(ConfigKey::WakeLines, Some(7))]).unwrap();

    assert_eq!(
        default
            .recall("")
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>(),
        ["default 0", "default 1", "default 2", "default 3"]
    );
    assert_eq!(
        work.recall("")
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>(),
        ["work first", "work 1", "work 2", "work 3"]
    );
    assert_eq!(default.config().unwrap().wake_lines, 96);
    assert_eq!(work.config().unwrap().wake_lines, 7);

    work.forget(block("0-1")).unwrap();
    assert!(matches!(
        work.zoom(block("0-3")).unwrap()[0],
        optmem::MemoryView::Summary { text: None, .. }
    ));
    assert_eq!(
        default.zoom(block("0-3")).unwrap()[0].to_string(),
        "#0-1 settled"
    );
}

#[test]
fn concurrent_named_stores_keep_ids_and_rows_separate() {
    let temp = tempfile::tempdir().unwrap();
    let default = store(temp.path());
    default.note(day(), "default stays").unwrap();
    let path = temp.path().to_path_buf();

    std::thread::scope(|scope| {
        for store_name in ["left", "right"] {
            let path = path.clone();
            scope.spawn(move || {
                let memory = OptMem::new(SqliteStorage::open_store(&path, store_name).unwrap());
                for i in 0..10 {
                    memory.note(day(), &format!("{store_name} {i}")).unwrap();
                }
            });
        }
    });

    for (store_name, other) in [("left", "right"), ("right", "left")] {
        let memory = OptMem::new(SqliteStorage::open_store(&path, store_name).unwrap());
        let entries = memory.recall("").unwrap().entries;
        assert_eq!(
            entries.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            (0..10).collect::<Vec<_>>()
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.text.starts_with(store_name))
        );
        assert_eq!(memory.recall(other).unwrap().total_matches, 0);
    }
    assert_eq!(default.recall("").unwrap().total_matches, 1);
}

#[test]
fn a_database_this_version_cannot_read_is_refused_and_left_alone() {
    let newer = tempfile::tempdir().unwrap();
    drop(store(newer.path()));
    database(newer.path())
        .pragma_update(None, "user_version", 2)
        .unwrap();
    let foreign = tempfile::tempdir().unwrap();
    database(foreign.path())
        .execute_batch("CREATE TABLE recipes (name TEXT)")
        .unwrap();
    let garbage = tempfile::tempdir().unwrap();
    fs::write(
        garbage.path().join(DATABASE_FILE),
        "not a database".repeat(100),
    )
    .unwrap();

    for dir in [newer.path(), foreign.path(), garbage.path()] {
        let before = fs::read(dir.join(DATABASE_FILE)).unwrap();
        for result in [SqliteStorage::open(dir), SqliteStorage::initialize(dir)] {
            let error = result.expect_err("refused");
            assert!(matches!(error, Error::Storage(_)), "{error}");
        }
        assert_eq!(fs::read(dir.join(DATABASE_FILE)).unwrap(), before);
    }
}
