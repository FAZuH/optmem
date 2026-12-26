use std::fs;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;

use optmem::ConfigKey;
use optmem::OptMem;
use optmem::storage::SqliteStorage;

fn open(dir: &std::path::Path) -> OptMem<SqliteStorage> {
    OptMem::new(SqliteStorage::open(dir).unwrap())
}

fn run(dir: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env("XDG_CONFIG_HOME", dir.join(".test-config"))
        .env("XDG_DATA_HOME", dir.join(".test-data"))
        .arg("--memory-dir")
        .arg(dir)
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
fn fresh_cli_lifecycle_and_exit_codes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    let absent = run(&dir, &["wake"]);
    assert!(!absent.status.success());
    assert!(stderr(&absent).contains("No memory at"));
    assert!(!dir.exists());
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(stdout(&init).contains("## Memory"));
    assert!(stdout(&init).contains("`memo wake`"));
    assert!(!stdout(&init).contains("{memo}"));
    assert!(!stdout(&init).contains(env!("CARGO_BIN_EXE_memo")));
    assert!(
        stdout(&init).contains("You're a subagent") || stdout(&init).contains("You are a subagent")
    );
    assert!(stdout(&run(&dir, &["init"])).contains("Found"));
    assert!(stdout(&run(&dir, &["wake"])).ends_with("You are awake.\n"));
    assert!(stdout(&run(&dir, &["note", "first fact"])).contains("Saved as #0"));
    let note = run(&dir, &["note", "second fact"]);
    assert!(note.status.success());
    assert!(stdout(&note).contains("Compress memories #0-1"));
    assert!(!run(&dir, &["nap", "0-1"]).status.success());
    assert!(stdout(&run(&dir, &["nap", "0-1", "two facts"])).contains("0-1 saved"));
    assert!(stdout(&run(&dir, &["zoom", "0-3"])).contains("#0-1 two facts"));
    assert!(stdout(&run(&dir, &["recall", "FIRST"])).contains("1 match."));
    assert!(stdout(&run(&dir, &["forget", "0-1"])).contains("Forgot 1 summary"));
    assert!(stdout(&run(&dir, &["nap"])).contains("Compress memories #0-1"));
    for args in [
        &["note", ""][..],
        &["zoom", "5-6"],
        &["config", "ENTRY_CHARS=999"],
        &["recall", "["],
    ] {
        assert!(!run(&dir, args).status.success());
    }
}

#[test]
fn missing_default_store_and_memory_dir_environment() {
    let home = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("HOME", home.path())
        .arg("wake")
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!home.path().join(".optmem").exists());
    let result = Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("HOME", home.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(home.path().join(".config/optmem/config.toml").exists());
    assert!(
        home.path()
            .join(".local/share/optmem/memory/optmem.db")
            .exists()
    );
    assert!(
        !home
            .path()
            .join(".local/share/optmem/memory/config")
            .exists()
    );
    let selected = home.path().join("selected");
    let result = Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("MEMORY_DIR", &selected)
        .arg("init")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(selected.join("optmem.db").exists());
}

fn spawn(dir: &std::path::Path, args: &[&str]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env("XDG_CONFIG_HOME", dir.join(".test-config"))
        .env("XDG_DATA_HOME", dir.join(".test-data"))
        .env("MEMORY_DIR", dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn assert_all_succeed(children: Vec<std::process::Child>) {
    for child in children {
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{}", stderr(&result));
    }
}

#[test]
fn processes_creating_the_same_memory_at_once_all_succeed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");

    assert_all_succeed((0..8).map(|_| spawn(&dir, &["init"])).collect());

    assert_eq!(open(&dir).len().unwrap(), 0);
}

#[test]
fn processes_writing_at_once_lose_nothing_and_keep_ids_contiguous() {
    let temp = tempfile::tempdir().unwrap();
    assert!(run(temp.path(), &["init"]).status.success());
    let batch = |name: &str| {
        let path = temp.path().join(name);
        let text: String = (0..100)
            .map(|i| format!("2099-01-01 {name} {i}\n"))
            .collect();
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (left, right) = (batch("left"), batch("right"));
    let mut children = vec![
        spawn(temp.path(), &["import", &left]),
        spawn(temp.path(), &["import", &right]),
    ];
    children.extend((0..16).map(|i| spawn(temp.path(), &["note", &format!("single {i}")])));

    assert_all_succeed(children);

    let memory = open(temp.path());
    let entries = memory.recall("").unwrap().entries;
    assert_eq!(
        entries.iter().map(|e| e.id).collect::<Vec<_>>(),
        (0..216).collect::<Vec<_>>()
    );
    let mut texts: Vec<_> = entries.into_iter().map(|e| e.text).collect();
    texts.sort_unstable();
    texts.dedup();
    assert_eq!(texts.len(), 216);
}

#[cfg(unix)]
#[test]
fn printed_command_uses_memo_on_path_and_quotes_the_directory_override() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("an identity's memories");
    assert!(run(&dir, &["init"]).status.success());
    run(&dir, &["note", "one"]);
    let result = run(&dir, &["note", "two"]);
    let text = stdout(&result);
    let command = text
        .lines()
        .find_map(|line| line.strip_prefix("Run: "))
        .unwrap()
        .replace("\"<your line>\"", "\"both\"");
    assert!(command.starts_with("memo "));
    assert!(!command.contains(env!("CARGO_BIN_EXE_memo")));
    let result = Command::new("/bin/sh")
        .args(["-c", &command])
        .env(
            "PATH",
            std::path::Path::new(env!("CARGO_BIN_EXE_memo"))
                .parent()
                .unwrap(),
        )
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env("XDG_CONFIG_HOME", dir.join(".test-config"))
        .env("XDG_DATA_HOME", dir.join(".test-data"))
        .env_remove("MEMORY_DIR")
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(stdout(&result).contains("0-1 saved"));
}

#[test]
fn cli_paging_expands_missing_summaries_and_uses_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    run(temp.path(), &["init"]);
    let source = temp.path().join("seed.txt");
    let text: String = (0..8).map(|i| format!("2026-10-07 memory {i}\n")).collect();
    fs::write(&source, text).unwrap();
    assert!(
        run(temp.path(), &["import", source.to_str().unwrap()])
            .status
            .success()
    );
    run(temp.path(), &["config", "WAKE_LINES=4", "PART_LINES=2"]);
    let first = run(temp.path(), &["wake"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(stdout(&first).contains("memory 0"));
    assert!(!stdout(&first).contains("Cannot wake"));
    assert!(stdout(&first).contains("wake 2 8"));
    assert!(!stdout(&first).contains("You are awake."));
    run(temp.path(), &["note", "arrived between pages"]);
    let second = run(temp.path(), &["wake", "2", "8"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(!stdout(&second).contains("arrived between pages"));
    for id in ["0-1", "2-3", "4-5", "6-7", "0-3", "4-7", "0-7"] {
        assert!(run(temp.path(), &["nap", id, "settled"]).status.success());
    }
    let settled = run(temp.path(), &["wake"]);
    assert!(settled.status.success(), "{}", stderr(&settled));
    assert!(!stdout(&settled).contains("Cannot wake"));
}

#[test]
fn note_survives_a_corrupt_summary_and_offers_to_rebuild_it() {
    let temp = tempfile::tempdir().unwrap();
    run(temp.path(), &["init"]);
    let memory = open(temp.path());
    for i in 0..32 {
        memory
            .note(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 7).unwrap(),
                &format!("fact {i}"),
            )
            .unwrap();
    }
    loop {
        let request = memory.next_compression(None).unwrap().unwrap();
        if request.block.size() == 32 {
            break;
        }
        memory
            .submit_summary(request.block, &request.version, "settled")
            .unwrap();
    }
    rusqlite::Connection::open(temp.path().join("optmem.db"))
        .unwrap()
        .execute("UPDATE summaries SET text = '' WHERE size = 16", [])
        .unwrap();
    let result = run(temp.path(), &["note", "this was still saved"]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(stdout(&result).contains("Saved as #32."));
    assert!(stdout(&result).contains("Compress memories #0-15"));
    assert_eq!(memory.len().unwrap(), 33);
}

#[test]
fn store_selection_by_flag_and_env_isolates_named_stores() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    assert!(run(&dir, &["init"]).status.success());

    let note = run(&dir, &["--store", "team/work", "note", "only in work"]);
    assert!(note.status.success(), "{}", stderr(&note));
    assert!(stdout(&note).contains("Saved as #0"));
    let default = run(&dir, &["wake"]);
    assert!(stdout(&default).contains("No memories yet"));
    assert!(!stdout(&default).contains("only in work"));
    let work = run(&dir, &["--store", "team/work", "wake"]);
    assert!(stdout(&work).contains("only in work"));
    assert!(stdout(&work).ends_with("You are awake.\n"));

    let env = Command::new(env!("CARGO_BIN_EXE_memo"))
        .env_remove("OPTMEM_CONFIG")
        .env("OPTMEM_STORE", "env-store")
        .env("XDG_CONFIG_HOME", dir.join(".test-config"))
        .env("XDG_DATA_HOME", dir.join(".test-data"))
        .arg("--memory-dir")
        .arg(&dir)
        .args(["note", "from env"])
        .output()
        .unwrap();
    assert!(env.status.success(), "{}", stderr(&env));

    let second = run(&dir, &["--store", "team/work", "note", "second work"]);
    assert!(stdout(&second).contains("--store team/work nap 0-1"));
    assert!(!stdout(&run(&dir, &["wake"])).contains("from env"));
    assert!(stdout(&run(&dir, &["--store", "env-store", "wake"])).contains("from env"));

    let default_memory = open(&dir);
    assert_eq!(default_memory.len().unwrap(), 0);
    let work_memory = OptMem::new(SqliteStorage::open_store(&dir, "team/work").unwrap());
    assert_eq!(work_memory.len().unwrap(), 2);
    assert_eq!(work_memory.recall("only").unwrap().total_matches, 1);
    let env_memory = OptMem::new(SqliteStorage::open_store(&dir, "env-store").unwrap());
    assert_eq!(env_memory.len().unwrap(), 1);

    let bad = run(&dir, &["--store", "../other", "note", "bad"]);
    assert!(!bad.status.success());
    assert!(stderr(&bad).contains("Invalid store name"));
}

#[test]
fn edit_changes_text_lists_covering_summaries_blank_and_drops() {
    let temp = tempfile::tempdir().unwrap();
    assert!(run(temp.path(), &["init"]).status.success());
    assert!(
        run(temp.path(), &["config", "WAKE_LINES=1"])
            .status
            .success()
    );
    for text in ["fact 0", "fact 1", "fact 2", "fact 3"] {
        assert!(run(temp.path(), &["note", text]).status.success());
    }
    for (block, text) in [("0-1", "pair 01"), ("2-3", "pair 23"), ("0-3", "all four")] {
        let result = run(temp.path(), &["nap", block, text]);
        assert!(result.status.success(), "{}", stderr(&result));
    }

    let edit = run(temp.path(), &["edit", "1", "  changed  "]);
    assert!(edit.status.success(), "{}", stderr(&edit));
    let out = stdout(&edit);
    assert!(out.contains("Edited #1."), "{out}");
    assert!(out.contains("changed"), "{out}");
    assert!(out.contains("#0-1 pair 01"), "{out}");
    assert!(out.contains("#0-3 all four"), "{out}");
    assert!(!out.contains("Dropped"), "{out}");
    assert!(stdout(&run(temp.path(), &["recall", "changed"])).contains("#1 "));
    let wake = run(temp.path(), &["wake"]);
    assert!(wake.status.success(), "{}", stderr(&wake));
    assert!(stdout(&wake).contains("all four"));
    assert!(!stdout(&wake).contains("changed"));

    let conflict = run(temp.path(), &["edit", "1", "x", "--blank"]);
    assert!(!conflict.status.success());
    let missing_text = run(temp.path(), &["edit", "1"]);
    assert!(!missing_text.status.success());

    let blank = run(temp.path(), &["edit", "1", "--blank", "--drop-summaries"]);
    assert!(blank.status.success(), "{}", stderr(&blank));
    let out = stdout(&blank);
    assert!(out.contains("Edited #1."), "{out}");
    assert!(out.contains("#0-1") && out.contains("#0-3"), "{out}");
    assert!(out.contains("Dropped"), "{out}");
    assert!(out.contains("falls back to notes"), "{out}");
    let wake = run(temp.path(), &["wake"]);
    assert!(wake.status.success(), "{}", stderr(&wake));
    let out = stdout(&wake);
    assert!(out.contains("fact 0"), "{out}");
    assert!(out.contains("pair 23"), "{out}");
    assert!(!out.contains("all four"), "{out}");
    let nap = run(temp.path(), &["nap"]);
    assert!(nap.status.success(), "{}", stderr(&nap));
    assert!(
        stdout(&nap).contains("1 compression remains after this one."),
        "{}",
        stdout(&nap)
    );

    let memory = open(temp.path());
    assert_eq!(memory.len().unwrap(), 4);
    let entries = memory.recall("").unwrap().entries;
    assert_eq!(entries[1].id, 1);
    assert_eq!(entries[1].text, "");
    let due = memory.due_jobs().unwrap();
    assert!(due.iter().any(|job| job.block.to_string() == "0-1"));
    assert!(due.iter().any(|job| job.block.to_string() == "0-3"));

    let forget_missing = run(temp.path(), &["forget", "0-1"]);
    assert!(!forget_missing.status.success());
    assert!(
        stderr(&forget_missing).contains("No summary at 0-1."),
        "{}",
        stderr(&forget_missing)
    );
    let forget = run(temp.path(), &["forget", "2-3"]);
    assert!(forget.status.success(), "{}", stderr(&forget));
    assert!(
        stdout(&forget).contains("Forgot 1 summary, from 2-3 up"),
        "{}",
        stdout(&forget)
    );

    let missing = run(temp.path(), &["edit", "99", "x"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("No memory #99"),
        "{}",
        stderr(&missing)
    );

    let added = run(temp.path(), &["note", "fifth"]);
    assert!(stdout(&added).contains("Saved as #4"));
    assert_eq!(memory.len().unwrap(), 5);

    assert!(
        run(temp.path(), &["--store", "work", "init"])
            .status
            .success()
    );
    assert!(
        run(temp.path(), &["--store", "work", "note", "work fact"])
            .status
            .success()
    );
    let named = run(
        temp.path(),
        &["--store", "work", "edit", "0", "work changed"],
    );
    assert!(named.status.success(), "{}", stderr(&named));
    let work =
        OptMem::new(optmem::storage::SqliteStorage::open_store(temp.path(), "work").unwrap());
    assert_eq!(work.recall("work changed").unwrap().total_matches, 1);
    assert_eq!(memory.recall("work changed").unwrap().total_matches, 0);
}

#[test]
fn named_store_stored_config_applies_without_user_config() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("memory");
    let default = OptMem::new(SqliteStorage::initialize(&dir).unwrap());
    default
        .configure(&[(ConfigKey::EntryChars, Some(20))])
        .unwrap();
    let work = OptMem::new(SqliteStorage::initialize_store(&dir, "work").unwrap());
    work.configure(&[(ConfigKey::EntryChars, Some(5))]).unwrap();

    let too_long = run(&dir, &["--store", "work", "note", "123456"]);
    assert!(!too_long.status.success());
    assert!(
        stderr(&too_long).contains("limit 5"),
        "{}",
        stderr(&too_long)
    );
    let named = run(&dir, &["--store", "work", "note", "12345"]);
    assert!(named.status.success(), "{}", stderr(&named));
    assert!(stdout(&named).contains("Saved as #0"));

    let default_note = run(&dir, &["note", "1234567890"]);
    assert!(default_note.status.success(), "{}", stderr(&default_note));
    let long = "x".repeat(21);
    let default_too_long = run(&dir, &["note", long.as_str()]);
    assert!(!default_too_long.status.success());
    assert!(
        stderr(&default_too_long).contains("limit 20"),
        "{}",
        stderr(&default_too_long)
    );
    assert!(!dir.join(".test-config/optmem/config.toml").exists());
}
