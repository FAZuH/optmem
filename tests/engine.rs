use std::io::Cursor;
use std::sync::Arc;

use chrono::NaiveDate;
use optmem::Block;
use optmem::ConfigKey;
use optmem::Error;
use optmem::MemoryView;
use optmem::OptMem;
use optmem::SummaryStatus;
use optmem::Wake;
use optmem::cover;
use optmem::storage::MemoryStorage;
use optmem::storage::SqliteStorage;
use optmem::storage::Storage;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 7).unwrap()
}
fn block(id: &str) -> Block {
    id.parse().unwrap()
}

fn settle<S: Storage>(memory: &OptMem<S>) -> usize {
    let mut settled = 0;
    while let Some(request) = memory.next_compression(None).unwrap() {
        assert_eq!(
            memory
                .submit_summary(request.block, &request.version, "lasting facts")
                .unwrap(),
            SummaryStatus::Saved
        );
        settled += 1;
    }
    settled
}

fn exercise_backend<S: Storage>(store: S) {
    let memory = OptMem::new(store);
    assert!(memory.is_empty().unwrap());
    assert!(matches!(memory.wake(1, None).unwrap(), Wake::Ready(page) if page.entries.is_empty()));
    for i in 0..32 {
        assert_eq!(
            memory.note(day(), &format!("memory {i}: café")).unwrap().id,
            i
        );
    }
    memory
        .configure(&[(ConfigKey::WakeLines, Some(8))])
        .unwrap();
    assert!(matches!(memory.wake(1, None).unwrap(), Wake::Ready(_)));
    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("0-1"));
    assert_eq!(request.sources.len(), 2);
    assert_eq!(request.remaining, 30);
    assert!(matches!(
        memory.submit_summary(block("0-3"), "wrong", "out of order"),
        Err(Error::WrongBlock { .. })
    ));
    assert_eq!(
        memory
            .submit_summary(block("0-1"), &request.version, "first pair")
            .unwrap(),
        SummaryStatus::Saved
    );
    assert_eq!(
        memory
            .submit_summary(block("0-1"), "stale", "overwrite")
            .unwrap(),
        SummaryStatus::AlreadySettled
    );
    assert_eq!(settle(&memory), 30);
    let Wake::Ready(page) = memory.wake(1, None).unwrap() else {
        panic!("settled tree failed to wake");
    };
    assert_eq!(page.entries.len(), 8);
    assert_eq!(page.entries.last().unwrap().block().lo(), 31);
    assert_eq!(memory.recall("^#7 .*CAFÉ$").unwrap().total_matches, 1);
    assert_eq!(memory.recall("2026-10-07").unwrap().total_matches, 32);
    assert_eq!(
        memory.zoom(block("0-1")).unwrap()[0].to_string(),
        "#0 2026-10-07 memory 0: café"
    );
    assert_eq!(
        memory.zoom(block("0-3")).unwrap()[0].to_string(),
        "#0-1 first pair"
    );
    assert_eq!(
        memory
            .submit_summary(block("0-1"), "stale", "overwrite")
            .unwrap(),
        SummaryStatus::AlreadySettled
    );
    let gone = memory.forget(block("0-7")).unwrap();
    assert_eq!(gone.len(), 7);
    assert_eq!(memory.len().unwrap(), 32);
    assert!(matches!(
        memory.zoom(block("0-15")).unwrap()[0],
        MemoryView::Summary { text: None, .. }
    ));
    assert!(matches!(memory.wake(1, None).unwrap(), Wake::Ready(_)));
    assert_eq!(settle(&memory), 7);
    assert!(matches!(memory.wake(1, None).unwrap(), Wake::Ready(_)));
    assert!(memory.forget(block("1024-1025")).is_err());
    assert!(memory.zoom(block("1024-2047")).is_err());
    memory.note(day(), "new tail").unwrap();
    assert_eq!(memory.zoom(block("32-33")).unwrap().len(), 1);
    assert_eq!(
        memory.zoom(block("32-63")).unwrap()[0].to_string(),
        "#32-47 not compressed yet"
    );
    assert!(memory.wake(1, Some(34)).is_err());
    assert_eq!(memory.pending_count(Some(4)).unwrap(), 0);
}

#[test]
fn in_memory_backend_conformance() {
    exercise_backend(MemoryStorage::new());
}

#[test]
fn sqlite_backend_conformance() {
    let temp = tempfile::tempdir().unwrap();
    exercise_backend(SqliteStorage::initialize(temp.path()).unwrap());
}

#[test]
fn runtime_selected_storage_is_object_safe() {
    let backend: Box<dyn Storage> = Box::new(MemoryStorage::new());
    let memory = OptMem::new(backend);
    memory.note(day(), "no files involved").unwrap();
    assert_eq!(memory.len().unwrap(), 1);
}

#[test]
fn cover_invariants_across_shapes_and_budgets() {
    for count in (1..400).chain([1000, 4096, 10000, 65536, 100003, u64::MAX]) {
        for budget in [count.count_ones() as usize, 16, 96, 320] {
            if budget < count.count_ones() as usize {
                assert!(cover(count, budget).is_err());
                continue;
            }
            let blocks = cover(count, budget).unwrap();
            assert!(blocks.len() <= budget, "{count}, {budget}");
            assert_eq!(blocks[0].lo(), 0);
            assert_eq!(blocks.last().unwrap().hi(), count);
            for pair in blocks.windows(2) {
                assert_eq!(pair[0].hi(), pair[1].lo());
                assert!(
                    pair[0].size() >= pair[1].size(),
                    "detail reversed: {count}, {budget}"
                );
            }
            for b in blocks {
                assert!(b.size().is_power_of_two());
                assert_eq!(b.lo() % b.size(), 0);
            }
        }
    }
    assert!(cover(1, 0).is_err());
    assert!(matches!(
        cover(3, 1),
        Err(Error::InsufficientBudget { minimum: 2, .. })
    ));
    assert!(cover(0, 1).unwrap().is_empty());
}

#[test]
fn block_ids_are_validated_without_overflow() {
    for id in [
        "",
        "0",
        "0-0",
        "3-9",
        "5-6",
        "9-3",
        "0--1",
        "-1-0",
        "+0-1",
        "0-18446744073709551615",
        "0-1x",
    ] {
        assert!(id.parse::<Block>().is_err(), "{id}");
    }
    assert!(Block::new(2, 1).is_err());
    assert!(Block::new(0, 0).is_err());
    assert!(Block::new(0, 1).unwrap().halves().is_err());
    assert_eq!(block("16-31").hi(), 32);
}

#[test]
fn utf8_and_single_line_limits_are_byte_based() {
    let memory = OptMem::new(MemoryStorage::new());
    for text in [
        "",
        "   ",
        "one\ntwo",
        "one\rtwo",
        &"x".repeat(281),
        &"ã".repeat(150),
    ] {
        assert!(memory.note(day(), text).is_err());
    }
    assert_eq!(
        memory.note(day(), &"ã".repeat(140)).unwrap().text.len(),
        280
    );
    assert_eq!(memory.note(day(), "  café  ").unwrap().text, "café");
    assert!(
        memory
            .submit_summary(block("0-1"), "", "two\nlines")
            .is_err()
    );
    assert_eq!(memory.pending_count(None).unwrap(), 1);
    memory
        .configure(&[(ConfigKey::EntryChars, Some(10))])
        .unwrap();
    assert!(memory.note(day(), "longer than ten").is_err());
    assert!(
        memory
            .configure(&[(ConfigKey::EntryChars, Some(281))])
            .is_err()
    );
    assert!(
        memory
            .configure(&[(ConfigKey::WakeLines, Some(0))])
            .is_err()
    );
    memory.configure(&[(ConfigKey::EntryChars, None)]).unwrap();
    assert_eq!(memory.config().unwrap().entry_chars, 280);
}

#[test]
fn import_is_validated_before_any_append() {
    let memory = OptMem::new(MemoryStorage::new());
    for source in [
        "",
        "2027-99-99 impossible\n",
        "2026-10-07 good\n2026-10-06 backwards\n",
        "2026-10-07 good\n2026-10-08 \n",
        "2026-1-01 bad\n",
        "0000-01-01 bad\n",
    ] {
        assert!(memory.import(Cursor::new(source)).is_err());
        assert!(memory.is_empty().unwrap());
    }
    assert!(memory.import(Cursor::new(b"2026-10-07 caf\xe9")).is_err());
    let result = memory
        .import(Cursor::new(
            "\n2026-10-07 first\n2026-10-07 second\n2026-10-08 third\n",
        ))
        .unwrap();
    assert_eq!((result.first_id, result.count, result.pending), (0, 3, 1));
    assert!(memory.import(Cursor::new("2026-10-07 too old\n")).is_err());
    assert_eq!(memory.len().unwrap(), 3);
    assert!(
        memory
            .import(Cursor::new("2026-10-09 valid\n2026-10-10 no\rinternal\n"))
            .is_err()
    );
    assert_eq!(memory.len().unwrap(), 3);
}

#[test]
fn synthetic_life_and_snapshot_pagination() {
    let memory = OptMem::new(MemoryStorage::new());
    let source: String = (0..2000)
        .map(|i| format!("2026-10-07 memory number {i}: {}\n", "x".repeat(220)))
        .collect();
    memory.import(Cursor::new(source)).unwrap();
    let expected: u64 = (1..12).map(|i| 2000 / (1 << i)).sum();
    assert_eq!(memory.pending_count(None).unwrap(), expected);
    assert_eq!(settle(&memory) as u64, expected);
    memory
        .configure(&[
            (ConfigKey::PartLines, Some(5)),
            (ConfigKey::PartChars, Some(1500)),
        ])
        .unwrap();
    let Wake::Ready(first) = memory.wake(1, None).unwrap() else {
        panic!();
    };
    assert!(first.total_parts > 1);
    assert!(first.next_compression.is_none());
    memory.note(day(), "arrived during reading").unwrap();
    settle(&memory);
    let Wake::Ready(again) = memory.wake(1, Some(first.snapshot)).unwrap() else {
        panic!();
    };
    assert_eq!(first, again);
    let mut entries = Vec::new();
    for part in 1..=first.total_parts {
        let Wake::Ready(page) = memory.wake(part, Some(first.snapshot)).unwrap() else {
            panic!();
        };
        assert!(page.entries.len() <= 5);
        assert!(
            page.entries
                .iter()
                .map(|e| e.to_string().len() + 1)
                .sum::<usize>()
                <= 1500
        );
        entries.extend(page.entries);
    }
    assert_eq!(entries.len(), 96);
    assert_eq!(entries.last().unwrap().block().lo(), 1999);
    assert!(memory.wake(first.total_parts + 1, None).is_err());
    assert!(memory.wake(0, None).is_err());
}

#[test]
fn large_compressions_use_two_summaries_small_ones_use_raw() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..32 {
        memory.note(day(), &format!("raw {i}")).unwrap();
    }
    while let Some(request) = memory.next_compression(None).unwrap() {
        if request.block.size() <= 16 {
            assert_eq!(request.sources.len() as u64, request.block.size());
            assert!(
                request
                    .sources
                    .iter()
                    .all(|v| matches!(v, MemoryView::Raw(_)))
            );
        } else {
            assert_eq!(request.sources.len(), 2);
            assert!(
                request
                    .sources
                    .iter()
                    .all(|v| matches!(v, MemoryView::Summary { text: Some(_), .. }))
            );
        }
        memory
            .submit_summary(request.block, &request.version, "summary")
            .unwrap();
    }
}

#[test]
fn view_renders_bounded_lines_without_clock_text_or_prompts() {
    let memory = OptMem::new(MemoryStorage::new());
    assert_eq!(memory.view(None).unwrap(), "");
    for i in 0..3 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    assert_eq!(memory.view(Some(0)).unwrap(), "");
    let one = memory.view(Some(1)).unwrap();
    assert_eq!(one.lines().count(), 1);
    assert!(!one.contains("Compress"));
    let two = memory.view(Some(2)).unwrap();
    assert_eq!(two.lines().count(), 2);
    assert!(two.contains("fact 0"));
    assert!(two.contains("fact 1"));
    assert!(!two.contains("not compressed yet"));
    assert!(!two.contains("Compress"));
    assert_eq!(two, memory.view(Some(2)).unwrap());
    let three = memory.view(Some(3)).unwrap();
    assert_eq!(three.lines().count(), 3);
    assert!(three.contains("fact 0") && three.contains("fact 2"));
    let version = memory.current_version(block("0-1")).unwrap().unwrap();
    memory
        .submit_summary(block("0-1"), &version, "first pair")
        .unwrap();
    let changed = memory.view(Some(2)).unwrap();
    assert!(changed.contains("first pair"));
    assert_ne!(two, changed);

    for i in 3..8 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    for budget in 0..=8 {
        let view = memory.view(Some(budget)).unwrap();
        assert!(view.lines().count() <= budget, "{budget}: {view:?}");
        assert_eq!(view.is_empty(), budget == 0);
        assert!(!view.contains("Compress"));
    }
    assert_eq!(memory.view(Some(8)).unwrap().lines().count(), 8);
    assert_eq!(memory.view(Some(20)).unwrap().lines().count(), 8);
}

#[test]
fn missing_or_corrupt_summaries_expand_but_stale_versions_are_refused() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..4 {
        memory.note(day(), &format!("note {i}")).unwrap();
    }
    memory
        .configure(&[(ConfigKey::WakeLines, Some(2))])
        .unwrap();
    assert!(matches!(memory.wake(1, None).unwrap(), Wake::Ready(_)));
    let jobs = memory.due_jobs().unwrap();
    assert_eq!(
        jobs.iter().map(|job| job.block).collect::<Vec<_>>(),
        [block("0-1"), block("2-3"), block("0-3")]
    );
    let job = jobs.iter().find(|job| job.block == block("0-3")).unwrap();
    assert_eq!(job.max_bytes, 280);
    assert_eq!(job.sources.len(), 4);
    assert!(!job.version.is_empty());
    let manifest = memory.view(Some(4)).unwrap();
    assert_eq!(manifest, memory.view(Some(4)).unwrap());
    assert!(manifest.contains("note 0"));
    assert!(manifest.contains("note 3"));
    assert!(!manifest.contains("Compress"));
    let saved = memory
        .submit_summary(block("0-1"), &jobs[0].version, "pair")
        .unwrap();
    assert_eq!(saved, SummaryStatus::Saved);
    assert_eq!(
        memory
            .submit_summary(block("0-1"), "anything", "again")
            .unwrap(),
        SummaryStatus::AlreadySettled
    );
    let current = memory.due_jobs().unwrap();
    assert_eq!(current[0].block, block("2-3"));
    assert_eq!(current[0].version, jobs[1].version);
    assert!(matches!(
        memory.submit_summary(block("2-3"), "wrong version", "stale"),
        Err(Error::StaleVersion { .. })
    ));
    memory
        .submit_summary(block("2-3"), &current[0].version, "second pair")
        .unwrap();
    let gone = memory.forget(block("0-1")).unwrap();
    assert!(!gone.is_empty());
    let view = memory.view(None).unwrap();
    assert!(view.contains("note 0"));
    assert!(view.contains("note 1"));
}

#[test]
fn recall_retains_only_newest_bounded_matches() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..5000 {
        memory
            .note(day(), &format!("probe {i}: {}", "x".repeat(220)))
            .unwrap();
    }
    memory
        .configure(&[(ConfigKey::PartChars, Some(1000))])
        .unwrap();
    let hits = memory.recall("PROBE").unwrap();
    assert_eq!(hits.total_matches, 5000);
    assert!(hits.entries.len() < 5);
    assert_eq!(hits.entries.last().unwrap().id, 4999);
    assert!(
        hits.entries
            .iter()
            .map(|e| e.to_string().len() + 1)
            .sum::<usize>()
            <= 1000
    );
    assert_eq!(memory.recall("^#7 ").unwrap().entries[0].id, 7);
    assert_eq!(memory.recall("no such word").unwrap().total_matches, 0);
    assert!(memory.recall("[").is_err());
}

#[test]
fn in_memory_concurrent_writers_assign_unique_ids() {
    let memory = Arc::new(OptMem::new(MemoryStorage::new()));
    let handles: Vec<_> = (0..16)
        .map(|i| {
            let memory = memory.clone();
            std::thread::spawn(move || memory.note(day(), &format!("parallel {i}")).unwrap().id)
        })
        .collect();
    let mut ids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..16).collect::<Vec<_>>());
}

#[test]
fn config_changes_are_all_or_nothing_and_do_not_leak_between_stores() {
    let first = OptMem::new(MemoryStorage::new());
    let second = OptMem::new(MemoryStorage::new());
    assert!(
        first
            .configure(&[
                (ConfigKey::WakeLines, Some(10)),
                (ConfigKey::EntryChars, Some(999))
            ])
            .is_err()
    );
    assert_eq!(first.config().unwrap().wake_lines, 96);
    first
        .configure(&[(ConfigKey::WakeLines, Some(10))])
        .unwrap();
    assert_eq!(second.config().unwrap().wake_lines, 96);
}

fn settle_named<S: Storage>(memory: &OptMem<S>, label: &str) -> usize {
    let mut settled = 0;
    while let Some(request) = memory.next_compression(None).unwrap() {
        memory
            .submit_summary(
                request.block,
                &request.version,
                &format!("{label} {}", request.block),
            )
            .unwrap();
        settled += 1;
    }
    settled
}

fn edit_keeps_identity_and_reports_covering<S: Storage>(store: S) {
    let memory = OptMem::new(store);
    for i in 0..8 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    assert_eq!(settle_named(&memory, "summary"), 7);
    memory
        .configure(&[(ConfigKey::WakeLines, Some(2))])
        .unwrap();
    let outcome = memory.edit(2, "  revised  ", false).unwrap();
    assert_eq!(outcome.memory.id, 2);
    assert_eq!(outcome.memory.date, day());
    assert_eq!(outcome.memory.text, "revised");
    assert!(outcome.dropped.is_empty());
    let listed: Vec<String> = outcome
        .summaries
        .iter()
        .map(|s| format!("#{}", s.block))
        .collect();
    assert_eq!(listed, ["#2-3", "#0-3", "#0-7"]);
    assert_eq!(outcome.summaries[0].text, "summary 2-3");
    assert_eq!(outcome.summaries[1].text, "summary 0-3");
    assert_eq!(outcome.summaries[2].text, "summary 0-7");
    assert_eq!(memory.len().unwrap(), 8);
    assert_eq!(memory.recall("revised").unwrap().entries[0].id, 2);
    assert_eq!(memory.recall("fact 2").unwrap().total_matches, 0);
    assert_eq!(memory.recall("").unwrap().entries[2].date, day());
    let view = memory.view(None).unwrap();
    assert!(view.contains("summary 0-3"));
    assert!(view.contains("summary 4-7"));
    assert!(!view.contains("revised"));
    assert_eq!(
        memory.zoom(block("0-3")).unwrap()[0].to_string(),
        "#0-1 summary 0-1"
    );
    assert_eq!(
        memory.zoom(block("4-7")).unwrap()[0].to_string(),
        "#4-5 summary 4-5"
    );
    assert!(matches!(
        memory.edit(8, "missing", false),
        Err(Error::MissingNote { id: 8, .. })
    ));
    assert!(memory.edit(2, "two\nlines", false).is_err());
    assert!(memory.edit(2, &"x".repeat(281), false).is_err());
    assert_eq!(memory.recall("revised").unwrap().total_matches, 1);
    let blanked = memory.edit(3, "   ", false).unwrap();
    assert_eq!(blanked.memory.text, "");
    assert_eq!(blanked.memory.id, 3);
    assert_eq!(blanked.memory.date, day());
    assert_eq!(memory.len().unwrap(), 8);
    assert_eq!(memory.recall("").unwrap().entries[3].text, "");
    assert_eq!(memory.note(day(), "tail").unwrap().id, 8);
}

#[test]
fn edit_keeps_identity_and_reports_covering_in_memory() {
    edit_keeps_identity_and_reports_covering(MemoryStorage::new());
}

#[test]
fn edit_keeps_identity_and_reports_covering_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    edit_keeps_identity_and_reports_covering(SqliteStorage::initialize(temp.path()).unwrap());
}

fn drop_all_covering_blocks<S: Storage>(store: S) {
    let memory = OptMem::new(store);
    for i in 0..32 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    while let Some(request) = memory.next_compression(None).unwrap() {
        if request.block.size() == 32 {
            break;
        }
        memory
            .submit_summary(
                request.block,
                &request.version,
                &format!("summary {}", request.block),
            )
            .unwrap();
    }
    memory
        .configure(&[(ConfigKey::WakeLines, Some(2))])
        .unwrap();
    let outcome = memory.edit(1, "changed one", true).unwrap();
    let blocks: Vec<String> = outcome
        .dropped
        .iter()
        .map(|block| format!("#{block}"))
        .collect();
    assert_eq!(blocks, ["#0-1", "#0-3", "#0-7", "#0-15"]);
    let listed: Vec<String> = outcome
        .summaries
        .iter()
        .map(|s| format!("#{}", s.block))
        .collect();
    assert_eq!(listed, ["#0-1", "#0-3", "#0-7", "#0-15"]);
    assert_eq!(memory.len().unwrap(), 32);
    assert_eq!(memory.recall("changed one").unwrap().entries[0].id, 1);
    let view = memory.view(None).unwrap();
    assert!(view.contains("changed one"));
    assert!(view.contains("fact 0"));
    assert!(!view.contains("summary 0-15"));
    let Wake::Ready(page) = memory.wake(1, None).unwrap() else {
        panic!("settled tree failed to wake");
    };
    assert!(
        page.entries
            .iter()
            .any(|entry| entry.to_string().contains("changed one"))
    );
    let due = memory.due_jobs().unwrap();
    assert!(due.iter().any(|job| job.block == block("0-1")));
    assert!(due.iter().any(|job| job.block == block("0-15")));
    assert!(!due.iter().any(|job| job.block == block("0-31")));
    assert_eq!(
        memory.zoom(block("16-31")).unwrap()[0].to_string(),
        "#16-23 summary 16-23"
    );
}

#[test]
fn drop_all_covering_blocks_in_memory() {
    drop_all_covering_blocks(MemoryStorage::new());
}

#[test]
fn drop_all_covering_blocks_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    drop_all_covering_blocks(SqliteStorage::initialize(temp.path()).unwrap());
}

fn edits_change_versions_at_every_level<S: Storage>(store: S) {
    let memory = OptMem::new(store);
    for i in 0..32 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    while let Some(request) = memory.next_compression(None).unwrap() {
        if request.block.size() == 32 {
            break;
        }
        memory
            .submit_summary(request.block, &request.version, "settled below top")
            .unwrap();
    }
    let jobs = memory.due_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].block, block("0-31"));
    let old = jobs[0].version.clone();
    memory.edit(17, "edited under a summary", false).unwrap();
    let jobs = memory.due_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].block, block("0-31"));
    assert_ne!(jobs[0].version, old);
    assert!(matches!(
        memory.submit_summary(block("0-31"), &old, "stale parent"),
        Err(Error::StaleVersion { .. })
    ));
}

#[test]
fn edits_change_versions_at_every_level_in_memory() {
    edits_change_versions_at_every_level(MemoryStorage::new());
}

#[test]
fn edits_change_versions_at_every_level_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    edits_change_versions_at_every_level(SqliteStorage::initialize(temp.path()).unwrap());
}

#[test]
fn edit_refuses_old_versions_and_leaves_non_covering_jobs_alone() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..4 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    let before = memory.due_jobs().unwrap();
    let version_of = |jobs: &[optmem::DueJob], block| {
        jobs.iter()
            .find(|job| job.block == block)
            .unwrap()
            .version
            .clone()
    };
    let old_pair = version_of(&before, block("0-1"));
    let old_parent = version_of(&before, block("0-3"));
    let other_pair = version_of(&before, block("2-3"));
    memory.edit(0, "changed first", false).unwrap();
    let after = memory.due_jobs().unwrap();
    assert_ne!(version_of(&after, block("0-1")), old_pair);
    assert_ne!(version_of(&after, block("0-3")), old_parent);
    assert_eq!(version_of(&after, block("2-3")), other_pair);
    assert!(matches!(
        memory.submit_summary(block("0-1"), &old_pair, "stale pair"),
        Err(Error::StaleVersion { .. })
    ));
    let pair = version_of(&after, block("0-1"));
    memory
        .submit_summary(block("0-1"), &pair, "new pair")
        .unwrap();
    let pair2 = version_of(&after, block("2-3"));
    memory
        .submit_summary(block("2-3"), &pair2, "other pair")
        .unwrap();
    assert!(matches!(
        memory.submit_summary(block("0-3"), &old_parent, "stale parent"),
        Err(Error::StaleVersion { .. })
    ));
}

#[test]
fn blank_note_renders_and_wakes_without_renumbering() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..3 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    let outcome = memory.edit(1, "", false).unwrap();
    assert!(outcome.summaries.is_empty());
    assert_eq!(outcome.memory.text, "");
    let view = memory.view(Some(3)).unwrap();
    assert_eq!(view.lines().count(), 3);
    assert!(view.lines().nth(1).unwrap().starts_with("#1 2026-10-07"));
    let Wake::Ready(page) = memory.wake(1, None).unwrap() else {
        panic!("blank note failed to wake");
    };
    assert_eq!(page.entries.len(), 3);
    assert_eq!(page.entries[1].to_string(), "#1 2026-10-07 ");
    assert_eq!(memory.note(day(), "tail").unwrap().id, 3);
    assert_eq!(memory.len().unwrap(), 4);
    assert!(memory.edit(1, "  ", false).unwrap().memory.text.is_empty());
}

fn settle_sparse_gap<S: Storage>(store: S) -> OptMem<S> {
    let memory = OptMem::new(store);
    for i in 0..8 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    assert_eq!(settle_named(&memory, "summary"), 7);
    memory
}

fn gap_pending_and_middle_forget<S: Storage>(store: S) {
    let memory = settle_sparse_gap(store);
    let outcome = memory.edit(3, "edited", true).unwrap();
    assert_eq!(
        outcome
            .dropped
            .iter()
            .map(|b| format!("#{b}"))
            .collect::<Vec<_>>(),
        ["#2-3", "#0-3", "#0-7"]
    );
    let due = memory.due_jobs().unwrap();
    assert_eq!(
        due.iter().map(|job| job.block).collect::<Vec<_>>(),
        [block("2-3"), block("0-3"), block("0-7")]
    );
    assert_eq!(memory.pending_count(None).unwrap(), 3);
    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("2-3"));
    assert_eq!(request.remaining, 2);

    let error = memory.forget(block("2-3")).unwrap_err();
    assert!(matches!(error, Error::Invalid(ref message) if message.contains("No summary at 2-3")));
    {
        let mut tx = memory.storage().transaction().unwrap();
        assert_eq!(tx.summary_count(2).unwrap(), 3);
        assert_eq!(tx.summary_count(4).unwrap(), 1);
        assert_eq!(tx.summary_count(8).unwrap(), 0);
    }
    let gone = memory.forget(block("0-1")).unwrap();
    assert_eq!(
        gone.iter().map(|b| b.to_string()).collect::<Vec<_>>(),
        ["0-1", "4-5", "6-7", "4-7"]
    );
    assert_eq!(memory.pending_count(None).unwrap(), 7);
}

#[test]
fn gap_pending_and_middle_forget_in_memory() {
    gap_pending_and_middle_forget(MemoryStorage::new());
}

#[test]
fn gap_pending_and_middle_forget_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    gap_pending_and_middle_forget(SqliteStorage::initialize(temp.path()).unwrap());
}

fn gap_forget_present_after_gap<S: Storage>(store: S) {
    let memory = settle_sparse_gap(store);
    memory.edit(3, "edited", true).unwrap();
    let gone = memory.forget(block("6-7")).unwrap();
    assert_eq!(
        gone.iter().map(|b| b.to_string()).collect::<Vec<_>>(),
        ["6-7", "4-7"]
    );
    {
        let mut tx = memory.storage().transaction().unwrap();
        assert_eq!(tx.summary_count(2).unwrap(), 2);
        assert_eq!(tx.summary_count(4).unwrap(), 0);
        assert_eq!(tx.summary_count(8).unwrap(), 0);
    }
    let gone = memory.forget(block("4-5")).unwrap();
    assert_eq!(
        gone.iter().map(|b| b.to_string()).collect::<Vec<_>>(),
        ["4-5"]
    );
    let error = memory.forget(block("4-5")).unwrap_err();
    assert!(matches!(error, Error::Invalid(ref message) if message.contains("No summary at 4-5")));
}

#[test]
fn gap_forget_present_after_gap_in_memory() {
    gap_forget_present_after_gap(MemoryStorage::new());
}

#[test]
fn gap_forget_present_after_gap_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    gap_forget_present_after_gap(SqliteStorage::initialize(temp.path()).unwrap());
}

fn gap_last_drop_and_submit<S: Storage>(store: S) {
    let memory = settle_sparse_gap(store);
    let outcome = memory.edit(7, "last edited", true).unwrap();
    assert_eq!(
        outcome
            .dropped
            .iter()
            .map(|b| format!("#{b}"))
            .collect::<Vec<_>>(),
        ["#6-7", "#4-7", "#0-7"]
    );
    let due = memory.due_jobs().unwrap();
    assert_eq!(
        due.iter().map(|job| job.block).collect::<Vec<_>>(),
        [block("6-7"), block("4-7"), block("0-7")]
    );
    assert_eq!(memory.pending_count(None).unwrap(), 3);
    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("6-7"));
    assert_eq!(request.remaining, 2);

    let version = |block| {
        memory
            .current_version(block)
            .unwrap()
            .expect("block is due")
    };
    assert!(matches!(
        memory.submit_summary(block("0-7"), &version(block("0-7")), "wrong next"),
        Err(Error::WrongBlock { requested, next })
            if requested == block("0-7") && next == block("6-7")
    ));
    assert_eq!(
        memory
            .submit_summary(block("6-7"), &version(block("6-7")), "rebuilt pair")
            .unwrap(),
        SummaryStatus::Saved
    );
    assert_eq!(memory.pending_count(None).unwrap(), 2);
    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("4-7"));
    assert_eq!(request.remaining, 1);
    memory
        .submit_summary(block("4-7"), &version(block("4-7")), "rebuilt half")
        .unwrap();
    memory
        .submit_summary(block("0-7"), &version(block("0-7")), "rebuilt top")
        .unwrap();
    assert_eq!(memory.pending_count(None).unwrap(), 0);
    assert!(memory.next_compression(None).unwrap().is_none());
}

#[test]
fn gap_last_drop_and_submit_in_memory() {
    gap_last_drop_and_submit(MemoryStorage::new());
}

#[test]
fn gap_last_drop_and_submit_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    gap_last_drop_and_submit(SqliteStorage::initialize(temp.path()).unwrap());
}

#[test]
fn gap_on_four_notes_reports_one_compression_remaining() {
    let memory = OptMem::new(MemoryStorage::new());
    for i in 0..4 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    assert_eq!(settle_named(&memory, "summary"), 3);
    memory.edit(1, "edited", true).unwrap();
    assert_eq!(memory.due_jobs().unwrap().len(), 2);
    assert_eq!(memory.pending_count(None).unwrap(), 2);
    let request = memory.next_compression(None).unwrap().unwrap();
    assert_eq!(request.block, block("0-1"));
    assert_eq!(request.remaining, 1);
}
