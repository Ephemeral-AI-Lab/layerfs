//! Step 1 of layerfs-project#545: merge records seek windows from the key
//! asked for (`window_visited` stays linear in notes read, never in their
//! position squared), `entries_after` answers key and value in one job with
//! the same answers in memory and after spilling, and the resident budget is
//! a caller argument (`MergeScratch::begin`).
use crate::support;
use layerfs_content::{
    EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
    IndexedRecordPage,
};
use layerfs_persistence::{MergeRecords, MergeScratch, RESIDENT_BYTES};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use support::*;

const BATCH_BYTES: usize = 64 * 1024;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn serial_key(kind: u32, n: u64) -> EditRecordKey {
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&n.to_be_bytes());
    EditRecordKey { kind, key }
}

fn put_kind(kind: u32, n: u64, value: Vec<u8>) -> EditRecordChange {
    EditRecordChange {
        key: serial_key(kind, n),
        expected: EditRecordExpected::Missing,
        value: Some(value),
    }
}

fn model_keys(
    model: &BTreeMap<EditRecordKey, Vec<u8>>,
    kind: u32,
    after: Option<[u8; 32]>,
) -> Vec<[u8; 32]> {
    let lower = match after {
        Some(a) => Bound::Excluded(EditRecordKey { kind, key: a }),
        None => Bound::Included(EditRecordKey { kind, key: [0; 32] }),
    };
    model
        .range((lower, Bound::Unbounded))
        .take_while(|(key, _)| key.kind == kind)
        .take(64)
        .map(|(key, _)| key.key)
        .collect()
}

fn model_page(
    model: &BTreeMap<EditRecordKey, Vec<u8>>,
    kind: u32,
    after: Option<[u8; 32]>,
) -> IndexedRecordPage {
    let lower = match after {
        Some(a) => Bound::Excluded(EditRecordKey { kind, key: a }),
        None => Bound::Included(EditRecordKey { kind, key: [0; 32] }),
    };
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for (key, value) in model.range((lower, Bound::Unbounded)) {
        if key.kind != kind {
            break;
        }
        if out.len() == 64 || (bytes != 0 && bytes + value.len() > BATCH_BYTES) {
            return (out, false);
        }
        bytes += value.len();
        out.push((key.key, value.clone()));
    }
    (out, true)
}

fn clone_changes(changes: &[EditRecordChange]) -> Vec<EditRecordChange> {
    changes
        .iter()
        .map(|change| EditRecordChange {
            key: change.key,
            expected: match &change.expected {
                EditRecordExpected::Missing => EditRecordExpected::Missing,
                EditRecordExpected::ExactBytes(bytes) => {
                    EditRecordExpected::ExactBytes(bytes.clone())
                }
            },
            value: change.value.clone(),
        })
        .collect()
}

fn model_apply(
    model: &BTreeMap<EditRecordKey, Vec<u8>>,
    changes: &[EditRecordChange],
) -> EditRecordApply {
    for (index, change) in changes.iter().enumerate() {
        let actual = model.get(&change.key);
        let matches = match &change.expected {
            EditRecordExpected::Missing => actual.is_none(),
            EditRecordExpected::ExactBytes(bytes) => actual == Some(bytes),
        };
        if !matches {
            return EditRecordApply::NotApplied {
                index,
                key: change.key,
                actual: actual.cloned(),
            };
        }
    }
    EditRecordApply::Applied
}

fn commit_model(model: &mut BTreeMap<EditRecordKey, Vec<u8>>, changes: Vec<EditRecordChange>) {
    for change in changes {
        match change.value {
            Some(value) => {
                model.insert(change.key, value);
            }
            None => {
                model.remove(&change.key);
            }
        }
    }
}

/// Full walk of one kind via `entries_after`, checking every page against
/// the model (keys, values, ordering, page bounds and exact end flag).
fn walk_entries(
    records: &mut MergeRecords,
    model: &BTreeMap<EditRecordKey, Vec<u8>>,
    kind: u32,
    after: Option<[u8; 32]>,
) -> usize {
    let mut after = after;
    let mut seen = 0usize;
    loop {
        let got = records
            .entries_after(kind, after)
            .unwrap()
            .expect("MergeRecords pages entries");
        let want = model_page(model, kind, after);
        assert_eq!(got, want, "entries page of kind {kind} after {after:?}");
        let ended = got.1;
        if got.0.is_empty() {
            assert!(ended, "an empty page ends its kind");
            break;
        }
        after = Some(got.0.last().unwrap().0);
        seen += got.0.len();
        if ended {
            break;
        }
    }
    seen
}

/// Windows from `after` must not read the records before it: seeking to the
/// middle or end of 100,000 records touches at most one window, and a whole
/// pass touches each record once (keys) or once plus one boundary per page.
#[test]
fn windows_seek_from_after_without_quadratic_rescanning() {
    let t = Temp::new("merge-window-seek");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let kind = 7u32;
    let mut visits_keys = Vec::new();
    let mut visits_entries = Vec::new();
    for n in [1_000u64, 100_000] {
        let mut records = scratch.begin(RESIDENT_BYTES);
        // Insert in pseudo-random order so arrival order is not key order.
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ n);
        let mut order: Vec<u64> = (0..n).collect();
        for i in (1..order.len()).rev() {
            let j = rng.below(i + 1);
            order.swap(i, j);
        }
        for chunk in order.chunks(60) {
            let mut sorted_chunk: Vec<u64> = chunk.to_vec();
            sorted_chunk.sort_unstable();
            let changes = sorted_chunk
                .into_iter()
                .map(|i| put_kind(kind, i, (i as u32).to_le_bytes().to_vec()))
                .collect();
            assert_eq!(records.apply(changes).unwrap(), EditRecordApply::Applied);
        }
        assert_eq!(records.work().spills, 0, "held within RESIDENT_BYTES");

        // Full key pass: each record examined once.
        let before = records.work().window_visited;
        let mut after = None;
        let mut seen = 0u64;
        loop {
            let page = records.keys_after(kind, after).unwrap();
            assert!(page.len() <= 64);
            if page.is_empty() {
                break;
            }
            after = Some(*page.last().unwrap());
            seen += page.len() as u64;
        }
        assert_eq!(seen, n);
        let key_visits = records.work().window_visited - before;
        assert_eq!(key_visits, n, "{n} records: keys visited once each");
        visits_keys.push(key_visits);

        // A single window near the end seeks directly: at most 64 slots read.
        let near_end = serial_key(kind, n - 2).key;
        let before = records.work().window_visited;
        let tail = records.keys_after(kind, Some(near_end)).unwrap();
        assert_eq!(tail, vec![serial_key(kind, n - 1).key]);
        assert!(records.work().window_visited - before <= 64);

        // Full entries pass: key and value together, linear visits, no file.
        let before = records.work();
        let walked = walk_entries_records_only(&mut records, kind, n);
        assert_eq!(walked, n);
        let after_work = records.work();
        let entry_visits = after_work.window_visited - before.window_visited;
        assert!(
            entry_visits <= n + n / 32 + 64,
            "{n} records: entries visited {entry_visits}, expected linear"
        );
        assert_eq!(
            after_work.reads - before.reads,
            0,
            "resident reads no statement"
        );
        assert_eq!(after_work.flushes - before.flushes, 0);
        assert_eq!(after_work.spills, 0);
        visits_entries.push(entry_visits);
        assert_eq!(records.end().spills, 0);
    }
    // 100x the notes visits at most ~100x the slots, not 10,000x.
    assert!(visits_keys[1] <= 120 * visits_keys[0]);
    assert!(visits_entries[1] <= 120 * visits_entries[0]);
    assert!(names(t.path()).is_empty());
}

fn walk_entries_records_only(records: &mut MergeRecords, kind: u32, expected_n: u64) -> u64 {
    let mut after = None;
    let mut seen = 0u64;
    loop {
        let (page, last) = records
            .entries_after(kind, after)
            .unwrap()
            .expect("MergeRecords pages entries");
        assert!(page.len() <= 64);
        assert!(!page.is_empty() || last);
        for (key, value) in &page {
            assert_eq!(key, &serial_key(kind, seen).key);
            assert_eq!(value, &(seen as u32).to_le_bytes());
            seen += 1;
        }
        if last {
            assert_eq!(seen, expected_n);
            break;
        }
        after = page.last().map(|(key, _)| *key);
    }
    seen
}

fn names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Boundaries: all-zero key, `after` absent between keys, `after` past the
/// end, kind isolation, large single values past 64 KiB and exact byte stop.
#[test]
fn entries_after_boundaries_and_value_budget() {
    let t = Temp::new("merge-entries-boundaries");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    for budget in [RESIDENT_BYTES, 4096] {
        let mut records = scratch.begin(budget);
        let mut model = BTreeMap::new();
        let zero = EditRecordKey {
            kind: 1,
            key: [0; 32],
        };
        let one = serial_key(1, 1);
        let mid = EditRecordKey {
            kind: 1,
            key: {
                let mut k = [0u8; 32];
                k[31] = 0x80;
                k
            },
        };
        let mut rows = vec![
            (zero, b"zero".to_vec()),
            (mid, b"mid".to_vec()),
            (one, b"one".to_vec()),
        ];
        for n in 10u64..18 {
            rows.push((serial_key(1, n), vec![(n % 251) as u8; 30 * 1024]));
        }
        rows.push((serial_key(1, 30), vec![9u8; 64 * 1024]));
        rows.push((
            EditRecordKey {
                kind: 2,
                key: [0; 32],
            },
            b"other kind".to_vec(),
        ));
        for (k, v) in &rows {
            model.insert(*k, v.clone());
        }
        // Apply in key-sorted batches within the 64 KiB value envelope.
        let mut by_key: BTreeMap<EditRecordKey, Vec<u8>> = rows.into_iter().collect();
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        for (key, value) in std::mem::take(&mut by_key) {
            if bytes > 0 && bytes + value.len() > BATCH_BYTES {
                assert_eq!(records.apply(batch).unwrap(), EditRecordApply::Applied);
                batch = Vec::new();
                bytes = 0;
            }
            bytes += value.len();
            batch.push(EditRecordChange {
                key,
                expected: EditRecordExpected::Missing,
                value: Some(value),
            });
        }
        if !batch.is_empty() {
            assert_eq!(records.apply(batch).unwrap(), EditRecordApply::Applied);
        }
        // Force a spill on the small budget, including over the 64 KiB value budget in pages.
        for n in 100u64..104 {
            records
                .apply(vec![put_kind(2, n, vec![3; 32 * 1024])])
                .unwrap();
            model.insert(serial_key(2, n), vec![3; 32 * 1024]);
        }

        for kind in [1u32, 2, 3] {
            for after in [
                None,
                Some([0; 32]),
                Some(zero.key),
                Some(mid.key),
                Some([0x7f; 32]),
                Some([0xff; 32]),
            ] {
                assert_eq!(
                    records.keys_after(kind, after).unwrap(),
                    model_keys(&model, kind, after),
                    "keys budget={budget} kind={kind}"
                );
                assert_eq!(
                    records.entries_after(kind, after).unwrap(),
                    Some(model_page(&model, kind, after)),
                    "entries budget={budget} kind={kind} after={after:?}"
                );
            }
            walk_entries(&mut records, &model, kind, None);
        }
        // All-zero key included for None, excluded for Some([0; 32]).
        assert_eq!(
            records.entries_after(1, None).unwrap().unwrap().0[0].0,
            [0; 32]
        );
        assert_ne!(
            records.entries_after(1, Some([0; 32])).unwrap().unwrap().0[0].0,
            [0; 32]
        );
        records.end();
    }
    assert!(names(t.path()).is_empty());
}

/// Custom budgets: `begin(0)` spills on the first non-empty batch (and an
/// empty batch still creates no file); a 16 MiB budget holds 12 MiB in memory
/// while the default 8 MiB spills at 8 MiB.
#[test]
fn resident_budget_is_a_caller_argument() {
    let t = Temp::new("merge-resident-budget");
    let scratch = MergeScratch::local(t.path().to_path_buf());

    let mut zero = scratch.begin(0);
    assert_eq!(zero.apply(Vec::new()).unwrap(), EditRecordApply::Applied);
    assert_eq!(zero.work().spills, 0, "empty batch opens no file");
    assert_eq!(zero.get(serial_key(1, 1)).unwrap(), None);
    assert_eq!(
        zero.entries_after(1, None).unwrap().unwrap(),
        (Vec::new(), true)
    );
    assert_eq!(
        zero.apply(vec![put_kind(1, 1, b"one".to_vec())]).unwrap(),
        EditRecordApply::Applied
    );
    assert_eq!(zero.work().spills, 1, "first record spills with budget 0");
    assert_eq!(zero.get(serial_key(1, 1)).unwrap(), Some(b"one".to_vec()));
    assert_eq!(
        zero.entries_after(1, None).unwrap().unwrap(),
        (vec![(serial_key(1, 1).key, b"one".to_vec())], true)
    );
    zero.end();

    let value = vec![5u8; 60 * 1024];
    let count = (12 * 1024 * 1024) / value.len();
    let mut big = scratch.begin(16 << 20);
    let mut default = scratch.begin(RESIDENT_BYTES);
    for n in 0..count {
        let change = put_kind(1, n as u64, value.clone());
        let other = put_kind(1, n as u64, value.clone());
        assert_eq!(big.apply(vec![change]).unwrap(), EditRecordApply::Applied);
        assert_eq!(
            default.apply(vec![other]).unwrap(),
            EditRecordApply::Applied
        );
    }
    assert_eq!(big.work().spills, 0, "16 MiB budget holds 12 MiB resident");
    assert_eq!(big.get(serial_key(1, 0)).unwrap(), Some(value.clone()));
    assert_eq!(default.work().spills, 1, "8 MiB default still spills");
    assert_eq!(default.get(serial_key(1, 0)).unwrap(), Some(value));
    big.end();
    default.end();
    assert!(names(t.path()).is_empty());
}

/// A spilled merge serves `entries_after` from its buffer and file merged in
/// memory: windows never flush the write-back buffer, every statement reads
/// the `(kind, key)` index, and buffered overwrites/tombstones show up before
/// and after a `keys_after` flush.
#[test]
fn spilled_entries_after_merges_buffer_without_flushing_per_window() {
    let t = Temp::new("merge-entries-no-flush");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(64 * 1024);
    let mut model = BTreeMap::new();

    for start in (0..40_000u32).step_by(60) {
        let mut batch = BTreeMap::new();
        for n in start..(start + 60).min(40_000) {
            let kind = if n % 2 == 0 { 1 } else { 2 };
            let value = (0..(40 + (n % 50)) as usize)
                .map(|b| (n as u8).wrapping_add(b as u8))
                .collect::<Vec<u8>>();
            let change = put_kind(kind, u64::from(n), value);
            model.insert(change.key, change.value.clone().unwrap());
            batch.insert(change.key, change);
        }
        assert_eq!(
            records.apply(batch.into_values().collect()).unwrap(),
            EditRecordApply::Applied
        );
    }
    // Leave unflushed overwrites and tombstones in the write-back buffer.
    let mut buffer_changes = BTreeMap::new();
    for n in (0..40_000u32).step_by(97).take(50) {
        let kind = if n % 2 == 0 { 1 } else { 2 };
        let key = serial_key(kind, u64::from(n));
        let expected = EditRecordExpected::ExactBytes(model.get(&key).unwrap().clone());
        let value = if n % 2 == 0 {
            Some(b"new value".to_vec())
        } else {
            None
        };
        let change = EditRecordChange {
            key,
            expected,
            value,
        };
        buffer_changes.insert(key, change);
    }
    let changes: Vec<EditRecordChange> = buffer_changes.into_values().collect();
    assert_eq!(model_apply(&model, &changes), EditRecordApply::Applied);
    assert_eq!(
        records.apply(clone_changes(&changes)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut model, changes);

    let before = records.work();
    let walked = walk_entries(&mut records, &model, 1, None);
    assert!(walked > 15_000, "kind 1 walked: {walked}");
    walk_entries(&mut records, &model, 2, None);
    let after_walk = records.work();
    assert_eq!(
        after_walk.flushes, before.flushes,
        "entries_after never flushes the write-back buffer"
    );
    assert_eq!(
        (
            after_walk.spill_scan_steps,
            after_walk.spill_sorts,
            after_walk.spill_auto_indexes
        ),
        (0, 0, 0),
        "every spill statement reads the (kind, key) index"
    );

    // keys_after flushes the buffer; answers must still equal the model.
    for kind in [1u32, 2] {
        let mut after = None;
        loop {
            let page = records.keys_after(kind, after).unwrap();
            assert_eq!(page, model_keys(&model, kind, after));
            if page.len() < 64 {
                break;
            }
            after = page.last().copied();
        }
    }
    assert!(records.work().flushes > after_walk.flushes);
    records.end();
    assert!(names(t.path()).is_empty());
}

/// Random puts, deletes, refused guards, point and multi-key reads, key
/// windows and `entries_after` pages interleaved: a merge that stays
/// resident and one forced to spill at 4 KiB both equal one model.
#[test]
fn random_operations_match_model_in_memory_and_spilled() {
    let t = Temp::new("merge-entries-random");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut resident = scratch.begin(32 << 20);
    let mut spilled = scratch.begin(4096);
    let mut model: BTreeMap<EditRecordKey, Vec<u8>> = BTreeMap::new();

    let mut pool: Vec<EditRecordKey> = Vec::new();
    for kind in 1u32..=4 {
        pool.push(EditRecordKey { kind, key: [0; 32] });
        for n in 0..180u32 {
            pool.push(serial_key(kind, u64::from(n)));
        }
    }
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);

    for step in 0..4_000u32 {
        match rng.below(10) {
            0..=3 => {
                // Random guarded batch, sorted unique keys, <= 64 KiB values.
                let mut picked: BTreeSet<EditRecordKey> = BTreeSet::new();
                for _ in 0..rng.below(40) + 1 {
                    let key = pool[rng.below(pool.len())];
                    picked.insert(key);
                }
                let mut changes = Vec::new();
                let mut bytes = 0usize;
                for key in picked {
                    let len = rng.below(3000);
                    if bytes + len > BATCH_BYTES {
                        continue;
                    }
                    bytes += len;
                    let value = (0..len).map(|_| rng.next() as u8).collect::<Vec<u8>>();
                    let current = model.get(&key).cloned();
                    let expected = match rng.below(4) {
                        0 => EditRecordExpected::Missing,
                        1 | 2 => match &current {
                            Some(bytes) => EditRecordExpected::ExactBytes(bytes.clone()),
                            None => EditRecordExpected::Missing,
                        },
                        _ => EditRecordExpected::ExactBytes(b"wrong guard".to_vec()),
                    };
                    let value = if rng.below(4) == 0 { None } else { Some(value) };
                    changes.push(EditRecordChange {
                        key,
                        expected,
                        value,
                    });
                }
                changes.sort_by(|a, b| a.key.cmp(&b.key));
                let expected = model_apply(&model, &changes);
                assert_eq!(
                    resident.apply(clone_changes(&changes)).unwrap(),
                    expected,
                    "resident apply step {step}"
                );
                assert_eq!(
                    spilled.apply(clone_changes(&changes)).unwrap(),
                    expected,
                    "spilled apply step {step}"
                );
                if expected == EditRecordApply::Applied {
                    commit_model(&mut model, changes);
                }
            }
            4 => {
                let keys: Vec<EditRecordKey> =
                    (0..64).map(|_| pool[rng.below(pool.len())]).collect();
                let want: Vec<Option<Vec<u8>>> =
                    keys.iter().map(|k| model.get(k).cloned()).collect();
                assert_eq!(resident.get_many(&keys).unwrap(), want);
                assert_eq!(spilled.get_many(&keys).unwrap(), want);
            }
            5 | 6 => {
                let kind = (rng.below(4) + 1) as u32;
                let after = match rng.below(3) {
                    0 => None,
                    _ => Some(pool[rng.below(pool.len())].key),
                };
                assert_eq!(
                    resident.keys_after(kind, after).unwrap(),
                    model_keys(&model, kind, after)
                );
                assert_eq!(
                    spilled.keys_after(kind, after).unwrap(),
                    model_keys(&model, kind, after)
                );
            }
            _ => {
                let kind = (rng.below(4) + 1) as u32;
                let after = match rng.below(3) {
                    0 => None,
                    _ => Some(pool[rng.below(pool.len())].key),
                };
                let want = model_page(&model, kind, after);
                assert_eq!(
                    resident.entries_after(kind, after).unwrap(),
                    Some(want.clone())
                );
                assert_eq!(spilled.entries_after(kind, after).unwrap(), Some(want));
            }
        }
        if step % 100 == 0 {
            for kind in 1u32..=4 {
                for key in pool.iter().filter(|k| k.kind == kind).take(5) {
                    assert_eq!(resident.get(*key).unwrap(), model.get(key).cloned());
                    assert_eq!(spilled.get(*key).unwrap(), model.get(key).cloned());
                }
                walk_entries(&mut resident, &model, kind, None);
                walk_entries(&mut spilled, &model, kind, None);
            }
        }
    }
    for kind in 1u32..=4 {
        walk_entries(&mut resident, &model, kind, None);
        walk_entries(&mut spilled, &model, kind, None);
        assert!(!model_page(&model, kind, None).0.is_empty());
    }
    assert_eq!(resident.work().spills, 0, "32 MiB budget stayed resident");
    assert!(spilled.work().spills == 1, "4 KiB budget spilled once");
    resident.end();
    spilled.end();
    assert!(names(t.path()).is_empty());
}

/// Spilled `entries_after` counts the write-back buffer slots its page
/// snapshot stepped over, even when file rows fill the page first.
#[test]
fn spilled_window_visited_counts_snapshot_buffer_slots() {
    let t = Temp::new("merge-window-visited-snapshot");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(4 * 1024);
    let mut model = BTreeMap::new();

    // Spill a base of low keys into the private spill file.
    let mut n = 0u64;
    while n < 4_000 {
        let mut batch = Vec::new();
        for k in n..(n + 50).min(4_000) {
            let change = put_kind(1, k, b"seed-value-16".to_vec());
            model.insert(change.key, change.value.clone().unwrap());
            batch.push(change);
        }
        assert_eq!(records.apply(batch).unwrap(), EditRecordApply::Applied);
        n += 50;
    }
    assert!(records.work().spills > 0, "base spilled to file");

    // Flush until `pending` is provably empty: `apply_buffered` adds the batch
    // first, then flushes all of `pending` once `pending_bytes` reaches
    // BUFFER_BYTES, so the `apply` that raises `flushes` leaves `pending` empty.
    let mut flush_key = 20_000u64;
    loop {
        let before_flush = records.work().flushes;
        let change = put_kind(1, flush_key, vec![b'f'; 64 * 1024]);
        model.insert(change.key, change.value.clone().unwrap());
        assert_eq!(
            records.apply(vec![change]).unwrap(),
            EditRecordApply::Applied
        );
        flush_key += 1;
        if records.work().flushes != before_flush {
            break;
        }
    }
    let flushes_before_high = records.work().flushes;

    // Buffer 200 high keys that stay unflushed (200 * (48 + 2) = 10,000 bytes).
    for start in [900_000u64, 900_050, 900_100, 900_150] {
        let batch: Vec<EditRecordChange> = (start..start + 50)
            .map(|k| {
                let change = put_kind(1, k, b"hv".to_vec());
                model.insert(change.key, change.value.clone().unwrap());
                change
            })
            .collect();
        assert_eq!(records.apply(batch).unwrap(), EditRecordApply::Applied);
    }
    assert_eq!(
        records.work().flushes,
        flushes_before_high,
        "all 200 high keys stay in the write-back buffer"
    );

    // File keys 0..64 fill the page before any of the 200 buffer keys is
    // consumed; the snapshot still visited all 200 buffer slots.
    let w0 = records.work().window_visited;
    let (rows, ended) = records
        .entries_after(1, None)
        .unwrap()
        .expect("MergeRecords pages entries");
    assert_eq!(rows.len(), 64);
    assert!(!ended);
    assert!(rows.iter().all(|(k, _)| *k < serial_key(1, 900_000).key));
    assert_eq!(
        records.work().window_visited - w0,
        200,
        "snapshot cursor visits counted, not only buffer slots merged into page"
    );

    // Answers still match the model with no per-window flush.
    let flushes_before_walk = records.work().flushes;
    let walked = walk_entries(&mut records, &model, 1, None);
    let want = model.keys().filter(|key| key.kind == 1).count();
    assert_eq!(walked, want);
    assert_eq!(records.work().flushes, flushes_before_walk);
    records.end();
    assert!(names(t.path()).is_empty());
}

/// Spilled `entries_after` with near-budget values returns one-row pages
/// without collecting unreturned file rows over and over.
#[test]
fn spilled_large_value_pages_do_not_refetch_unreturned_rows() {
    const ROWS: u64 = 512;
    const VALUE_LEN: usize = 60 * 1024;
    let t = Temp::new("merge-large-value-pages");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(256 * 1024);
    let mut model = BTreeMap::new();

    // One 60 KiB value per apply batch (`apply` caps batch value bytes at 64 KiB).
    for k in 0..ROWS {
        let change = put_kind(3, 100_000 + k, vec![(k % 251) as u8; VALUE_LEN]);
        model.insert(change.key, change.value.clone().unwrap());
        assert_eq!(
            records.apply(vec![change]).unwrap(),
            EditRecordApply::Applied
        );
    }
    assert!(records.work().spills > 0, "large values spilled to file");
    let before = records.work();
    let walked = walk_entries(&mut records, &model, 3, None);
    let after = records.work();
    assert_eq!(walked as u64, ROWS);
    // Each 5 values add 5 * (48 + 61_440) = 307_440 bytes and flush the buffer
    // whole (buffer limit 256 KiB, first spill at the 5th value); 102 flushes
    // put 510 values in the spill file and leave values 510 and 511 in `buf`.
    const IN_FILE: u64 = 510;
    assert_eq!(
        after.spill_rows_read - before.spill_rows_read,
        IN_FILE,
        "each of the 510 spilled rows collected once, never refetched per page"
    );
    assert_eq!(
        after.flushes, before.flushes,
        "paging never flushes the write-back buffer"
    );
    assert_eq!(
        (
            after.spill_scan_steps,
            after.spill_sorts,
            after.spill_auto_indexes
        ),
        (0, 0, 0),
        "large-value range reads still use the (kind, key) index"
    );
    records.end();
    assert!(names(t.path()).is_empty());
}

/// Spilled `entries_after` skips stale file rows overridden or tombstoned in the
/// write-back buffer and cuts pages on effective live rows only.
#[test]
fn spilled_tombstones_and_overrides_keep_exact_pages() {
    fn guarded_put(
        model: &BTreeMap<EditRecordKey, Vec<u8>>,
        key: EditRecordKey,
        value: Option<Vec<u8>>,
    ) -> EditRecordChange {
        let expected = match model.get(&key) {
            Some(cur) => EditRecordExpected::ExactBytes(cur.clone()),
            None => EditRecordExpected::Missing,
        };
        EditRecordChange {
            key,
            expected,
            value,
        }
    }

    // 1. R2 terminal tombstone: 10 KiB key 500 and 60 KiB key 502 in spill file,
    // tombstone on 502 in buffer, read after absent key 499 -> [500] with ended=true.
    let t = Temp::new("merge-spilled-tombstone-pages");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(64 * 1024);
    let mut model = BTreeMap::new();
    let k502 = serial_key(1, 502);

    for change in [
        put_kind(1, 500, vec![b'a'; 10 * 1024]),
        put_kind(1, 502, vec![b'b'; 60 * 1024]),
    ] {
        let one = vec![change];
        assert_eq!(
            records.apply(clone_changes(&one)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut model, one);
    }
    assert!(records.work().spills > 0, "base spilled to file");

    let tomb = guarded_put(&model, k502, None);
    let batch = vec![tomb];
    assert_eq!(
        records.apply(clone_changes(&batch)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut model, batch);
    let flushes_before = records.work().flushes;
    let after_499 = records
        .entries_after(1, Some(serial_key(1, 499).key))
        .unwrap()
        .unwrap();
    assert_eq!(
        after_499,
        model_page(&model, 1, Some(serial_key(1, 499).key))
    );
    assert!(
        after_499.1,
        "terminal tombstone page ends its kind with ended=true"
    );
    walk_entries(&mut records, &model, 1, Some(serial_key(1, 499).key));
    walk_entries(&mut records, &model, 1, None);
    assert_eq!(
        records.work().flushes,
        flushes_before,
        "entries_after never flushes buffer"
    );
    records.end();

    // 2. File successor and small replacement: keys 500 (10 KiB), 502 (60 KiB) and
    // 1004 (23 B) all land in file; tombstone 502 in `buf` must not hide 1004, and a
    // small replacement of 502 in `buf` must pack at its new size, not 60 KiB.
    let t2 = Temp::new("merge-spilled-successor-pages");
    let scratch2 = MergeScratch::local(t2.path().to_path_buf());
    let mut r2 = scratch2.begin(64 * 1024);
    let mut m2 = BTreeMap::new();
    let b_a = vec![put_kind(1, 500, vec![b'a'; 10 * 1024])];
    assert_eq!(
        r2.apply(clone_changes(&b_a)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut m2, b_a);
    let b_b = vec![
        put_kind(1, 502, vec![b'b'; 60 * 1024]),
        put_kind(1, 1004, vec![b's'; 23]),
    ];
    assert_eq!(
        r2.apply(clone_changes(&b_b)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut m2, b_b);
    assert!(
        r2.work().spills > 0,
        "500, 502 and 1004 all spilled to file"
    );

    let tomb2 = guarded_put(&m2, k502, None);
    let tb = vec![tomb2];
    assert_eq!(
        r2.apply(clone_changes(&tb)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut m2, tb);
    let successor_page = r2
        .entries_after(1, Some(serial_key(1, 499).key))
        .unwrap()
        .unwrap();
    assert_eq!(
        successor_page,
        model_page(&m2, 1, Some(serial_key(1, 499).key))
    );
    assert_eq!(
        successor_page.0.len(),
        2,
        "file successor 1004 must appear on page after tombstoned 60 KiB file row"
    );
    assert!(successor_page.1);

    // Replace buffer tombstone of 502 with a small live value (guard sees None).
    let replace_small = EditRecordChange {
        key: k502,
        expected: EditRecordExpected::Missing,
        value: Some(vec![b'r'; 17]),
    };
    let small_val = replace_small.value.clone().unwrap();
    assert_eq!(
        r2.apply(vec![replace_small]).unwrap(),
        EditRecordApply::Applied
    );
    m2.insert(k502, small_val);
    let got_now = r2
        .entries_after(1, Some(serial_key(1, 499).key))
        .unwrap()
        .unwrap();
    assert_eq!(got_now, model_page(&m2, 1, Some(serial_key(1, 499).key)));
    assert_eq!(
        got_now.0.len(),
        3,
        "500, small replacement 502 and 1004 all fit one page"
    );
    assert!(got_now.1);
    walk_entries(&mut r2, &m2, 1, None);
    walk_entries(&mut r2, &m2, 1, Some(serial_key(1, 501).key));
    r2.end();

    // 3. Random large-value / tombstone / overwrite equivalence across resident & spilled.
    let t3 = Temp::new("merge-large-tomb-random");
    let scratch3 = MergeScratch::local(t3.path().to_path_buf());
    let sizes = [
        0usize,
        1,
        23,
        1024,
        10 * 1024,
        40 * 1024,
        60 * 1024,
        63 * 1024,
    ];
    for seed in 0..8u64 {
        let mut resident = scratch3.begin(32 << 20);
        let mut spilled = scratch3.begin(if seed % 2 == 0 { 1024 } else { 256 * 1024 });
        let mut model: BTreeMap<EditRecordKey, Vec<u8>> = BTreeMap::new();
        let mut pool: Vec<EditRecordKey> = Vec::new();
        for kind in 1u32..=3 {
            for n in 0..14u64 {
                pool.push(serial_key(kind, 1_000 + n));
            }
        }
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64 ^ seed.wrapping_mul(0xD1B5_4A32_D192_ED03));
        for step in 0..120u32 {
            let mut picked: BTreeSet<EditRecordKey> = BTreeSet::new();
            for _ in 0..rng.below(3) + 1 {
                picked.insert(pool[rng.below(pool.len())]);
            }
            let mut changes = Vec::new();
            let mut bytes = 0usize;
            for key in picked {
                let len = sizes[rng.below(sizes.len())];
                if bytes + len > BATCH_BYTES {
                    continue;
                }
                bytes += len;
                let value = if rng.below(3) == 0 {
                    None
                } else {
                    Some(vec![(rng.next() & 0xff) as u8; len])
                };
                changes.push(guarded_put(&model, key, value));
            }
            changes.sort_by(|a, b| a.key.cmp(&b.key));
            if changes.is_empty() {
                continue;
            }
            let expected = model_apply(&model, &changes);
            assert_eq!(resident.apply(clone_changes(&changes)).unwrap(), expected);
            assert_eq!(spilled.apply(clone_changes(&changes)).unwrap(), expected);
            if expected == EditRecordApply::Applied {
                commit_model(&mut model, changes);
            }
            let kind = step % 3 + 1;
            let after = if step % 2 == 0 {
                None
            } else {
                Some(pool[rng.below(pool.len())].key)
            };
            walk_entries(&mut resident, &model, kind, after);
            walk_entries(&mut spilled, &model, kind, after);
        }
        resident.end();
        spilled.end();
    }
    assert!(names(t.path()).is_empty());
    assert!(names(t2.path()).is_empty());
    assert!(names(t3.path()).is_empty());
}

/// Exactly full pages (64 live rows or BATCH_BYTES of value bytes) at the end
/// of a kind report `ended = true` in memory and spilled, including when
/// tombstones or overrides in the buffer reduce a larger file to 64 live rows.
#[test]
fn exact_window_pages_report_exact_end_flag() {
    let t = Temp::new("merge-exact-window-end");
    let scratch = MergeScratch::local(t.path().to_path_buf());

    // 1. Resident exact 64 live rows.
    {
        let mut r = scratch.begin(RESIDENT_BYTES);
        let mut m = BTreeMap::new();
        let batch: Vec<_> = (0..64u64)
            .map(|i| put_kind(1, 100 + i, vec![b'a'; 100]))
            .collect();
        assert_eq!(
            r.apply(clone_changes(&batch)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut m, batch);
        assert_eq!(r.work().spills, 0, "64 small rows stay resident");
        let got = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(got, model_page(&m, 1, None));
        assert_eq!(got.0.len(), 64);
        assert!(got.1, "resident exact 64 at end has ended=true");
        walk_entries(&mut r, &m, 1, None);
        r.end();
    }

    // 2. Spilled exact 64 live rows (R2 repro: begin(0), all in file, buffer empty).
    {
        let mut r = scratch.begin(0);
        let mut m = BTreeMap::new();
        let batch: Vec<_> = (0..64u64)
            .map(|i| put_kind(1, 100 + i, vec![b'b'; 100]))
            .collect();
        assert_eq!(
            r.apply(clone_changes(&batch)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut m, batch);
        assert!(r.work().spills > 0, "64 rows spilled to file");
        let got = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(got, model_page(&m, 1, None));
        assert_eq!(got.0.len(), 64);
        assert!(got.1, "spilled exact 64 at end must have ended=true");
        walk_entries(&mut r, &m, 1, None);
        r.end();
    }

    // 3. Spilled 65 rows: first page 64 rows ended=false, second page 1 row ended=true.
    {
        let mut r = scratch.begin(0);
        let mut m = BTreeMap::new();
        let batch: Vec<_> = (0..65u64)
            .map(|i| put_kind(1, 200 + i, vec![b'c'; 64]))
            .collect();
        assert_eq!(
            r.apply(clone_changes(&batch)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut m, batch);
        let p1 = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(p1, model_page(&m, 1, None));
        assert_eq!(p1.0.len(), 64);
        assert!(!p1.1);
        let after = Some(p1.0.last().unwrap().0);
        let p2 = r.entries_after(1, after).unwrap().unwrap();
        assert_eq!(p2, model_page(&m, 1, after));
        assert_eq!(p2.0.len(), 1);
        assert!(p2.1);
        walk_entries(&mut r, &m, 1, None);
        r.end();
    }

    // 4. 65 spilled minus 1 tombstone = 64 live, plus extra tombstones in `buf`
    // after the last live row: trailing tombstones must not force ended=false.
    {
        let mut r = scratch.begin(0);
        let mut m = BTreeMap::new();
        let batch: Vec<_> = (0..65u64)
            .map(|i| put_kind(1, 300 + i, vec![b'd'; 64]))
            .collect();
        assert_eq!(
            r.apply(clone_changes(&batch)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut m, batch);

        let mut tomb_changes = Vec::new();
        for n in [332u64, 900, 901] {
            let key = serial_key(1, n);
            let expected = match m.get(&key) {
                Some(v) => EditRecordExpected::ExactBytes(v.clone()),
                None => EditRecordExpected::Missing,
            };
            tomb_changes.push(EditRecordChange {
                key,
                expected,
                value: None,
            });
        }
        assert_eq!(
            r.apply(clone_changes(&tomb_changes)).unwrap(),
            EditRecordApply::Applied
        );
        commit_model(&mut m, tomb_changes);
        let got = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(got, model_page(&m, 1, None));
        assert_eq!(got.0.len(), 64);
        assert!(got.1, "64 live + trailing tombstones in buf must end=true");

        // Also with a small buffer replacement of a middle spilled row.
        let key_mid = serial_key(1, 320);
        let cur = m.get(&key_mid).cloned().unwrap();
        let repl = EditRecordChange {
            key: key_mid,
            expected: EditRecordExpected::ExactBytes(cur),
            value: Some(vec![b'z'; 23]),
        };
        assert_eq!(r.apply(vec![repl]).unwrap(), EditRecordApply::Applied);
        m.insert(key_mid, vec![b'z'; 23]);
        let got2 = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(got2, model_page(&m, 1, None));
        assert_eq!(got2.0.len(), 64);
        assert!(got2.1);
        walk_entries(&mut r, &m, 1, None);
        r.end();
    }

    // 5. Exact BATCH_BYTES byte budget: 16 x 4096 = 65536 fills budget at end;
    // adding one more 1-byte row cuts at 16 rows with ended=false, next page ends.
    for extra_row in [false, true] {
        let mut resident = scratch.begin(RESIDENT_BYTES);
        let mut spilled = scratch.begin(0);
        let mut m = BTreeMap::new();
        let mut batch: Vec<_> = (0..16u64)
            .map(|i| put_kind(3, 500 + i, vec![b'q'; 4096]))
            .collect();
        if extra_row {
            batch.push(put_kind(3, 600, vec![b'z'; 1]));
        }
        for chunk in batch.chunks(4) {
            assert_eq!(
                resident.apply(clone_changes(chunk)).unwrap(),
                EditRecordApply::Applied
            );
            assert_eq!(
                spilled.apply(clone_changes(chunk)).unwrap(),
                EditRecordApply::Applied
            );
            commit_model(&mut m, clone_changes(chunk));
        }
        let g_res = resident.entries_after(3, None).unwrap().unwrap();
        let g_sp = spilled.entries_after(3, None).unwrap().unwrap();
        assert_eq!(g_res, model_page(&m, 3, None));
        assert_eq!(g_sp, model_page(&m, 3, None));
        assert_eq!(g_res, g_sp, "resident and spilled pages identical");
        assert_eq!(g_res.0.len(), 16);
        assert_eq!(
            g_res.1, !extra_row,
            "exact byte budget end flag matches remaining rows"
        );
        walk_entries(&mut resident, &m, 3, None);
        walk_entries(&mut spilled, &m, 3, None);
        resident.end();
        spilled.end();
    }

    assert!(names(t.path()).is_empty());
}

/// Replacing large packed values with tiny ones, or deleting slots, must
/// release the packed vector allocations even when logical `pending_bytes`
/// stays below the spill budget (no spill can mask retained capacity).
#[test]
fn churned_row_capacity_stays_bounded() {
    fn put_one(
        r: &mut MergeRecords,
        m: &mut BTreeMap<EditRecordKey, Vec<u8>>,
        change: EditRecordChange,
    ) {
        assert_eq!(
            r.apply(clone_changes(std::slice::from_ref(&change)))
                .unwrap(),
            EditRecordApply::Applied
        );
        commit_model(m, vec![change]);
    }

    let budget = 4 << 20;
    let big_len = 60 * 1024;
    let alloc_cap = 512 * 1024; // 512 KiB ceiling vs ~3.9 MiB per churned row without trim

    // A. Replace churn: fill a fresh 64-key row with 60 KiB values, replace
    // all 64 with 1-byte values, then move to a fresh key range and repeat.
    let t_a = Temp::new("merge-churn-replace");
    let scratch = MergeScratch::local(t_a.path().to_path_buf());
    let mut ra = scratch.begin(budget);
    let mut ma: BTreeMap<EditRecordKey, Vec<u8>> = BTreeMap::new();
    for round in 0..12u64 {
        let base_key = 10_000 + round * 1_000;
        let big_val = vec![b'a' + (round % 20) as u8; big_len];
        for slot in 0..64u64 {
            let ch = EditRecordChange {
                key: serial_key(1, base_key + slot),
                expected: match ma.get(&serial_key(1, base_key + slot)) {
                    Some(v) => EditRecordExpected::ExactBytes(v.clone()),
                    None => EditRecordExpected::Missing,
                },
                value: Some(big_val.clone()),
            };
            put_one(&mut ra, &mut ma, ch);
        }
        assert_eq!(
            ra.work().spills,
            0,
            "group insert stays under logical budget"
        );
        for slot in 0..64u64 {
            let key = serial_key(1, base_key + slot);
            let ch = EditRecordChange {
                key,
                expected: EditRecordExpected::ExactBytes(big_val.clone()),
                value: Some(vec![b's'; 1]),
            };
            put_one(&mut ra, &mut ma, ch);
        }
        let alloc = ra.work().pending_allocated_bytes;
        assert!(
            alloc < alloc_cap,
            "round {round}: retained packed allocation {alloc} bytes must stay under {alloc_cap} after shrinking 60 KiB values to 1 byte"
        );
        assert_eq!(
            ra.work().spills,
            0,
            "trimming, not spilling, freed capacity"
        );
        walk_entries(&mut ra, &ma, 1, None);
    }
    let work_a = ra.work();
    let sample_a = work_a.pending_allocated_bytes;
    assert!(sample_a > 0 && sample_a < alloc_cap);
    ra.end();

    // B. Delete churn leaving one key per row (sparse rows): grow 16 rows of 64
    // large values (adding in small logical batches below budget by shrinking
    // values between groups), then delete 63 of 64 keys per row -> only 16 tiny
    // slots remain, yet row buffers and outer rows vector must also shrink.
    let mut rb = scratch.begin(budget);
    let mut mb = BTreeMap::new();
    let mut kept = Vec::new();
    for round in 0..16u64 {
        let base_key = 50_000 + round * 1_000;
        let big_val = vec![b'A' + (round % 20) as u8; big_len];
        for slot in 0..64u64 {
            let key = serial_key(1, base_key + slot);
            put_one(
                &mut rb,
                &mut mb,
                EditRecordChange {
                    key,
                    expected: EditRecordExpected::Missing,
                    value: Some(big_val.clone()),
                },
            );
        }
        // Keep only slot 0 of each 64-key row as a 1-byte value and delete
        // slots 1..63 outright, leaving one tiny slot per row.
        for slot in 0..64u64 {
            let key = serial_key(1, base_key + slot);
            if slot != 0 {
                put_one(
                    &mut rb,
                    &mut mb,
                    EditRecordChange {
                        key,
                        expected: EditRecordExpected::ExactBytes(big_val.clone()),
                        value: None,
                    },
                );
            } else {
                let tiny = vec![b'k'; 1];
                put_one(
                    &mut rb,
                    &mut mb,
                    EditRecordChange {
                        key,
                        expected: EditRecordExpected::ExactBytes(big_val.clone()),
                        value: Some(tiny),
                    },
                );
                kept.push(key);
            }
        }
        assert_eq!(rb.work().spills, 0);
        let alloc = rb.work().pending_allocated_bytes;
        assert!(
            alloc < alloc_cap,
            "round {round}: sparse-row retained allocation {alloc} bytes must stay under {alloc_cap}"
        );
    }
    let mut mb_expected: BTreeMap<EditRecordKey, Vec<u8>> = BTreeMap::new();
    for key in kept {
        mb_expected.insert(key, vec![b'k'; 1]);
    }
    assert_eq!(mb, mb_expected);
    walk_entries(&mut rb, &mb, 1, None);
    let mut total_work = work_a;
    total_work.add(rb.work());
    assert_eq!(
        total_work.pending_allocated_bytes,
        sample_a.max(rb.work().pending_allocated_bytes)
    );
    assert!(total_work.pending_allocated_bytes < alloc_cap);
    rb.end();
    assert!(names(t_a.path()).is_empty());
}
