//! Step 1 of layerfs-project#545: merge records seek windows from the key
//! asked for (`window_visited` stays linear in notes read, never in their
//! position squared), `entries_after` answers key and value in one job.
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
        visits_entries.push(entry_visits);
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
    for budget in [RESIDENT_BYTES, 4 << 20] {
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

#[test]
fn random_operations_match_ordered_model() {
    let t = Temp::new("merge-entries-random");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut resident = scratch.begin(32 << 20);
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
            }
            _ => {
                let kind = (rng.below(4) + 1) as u32;
                let after = match rng.below(3) {
                    0 => None,
                    _ => Some(pool[rng.below(pool.len())].key),
                };
                let want = model_page(&model, kind, after);
                assert_eq!(resident.entries_after(kind, after).unwrap(), Some(want));
            }
        }
        if step % 100 == 0 {
            for kind in 1u32..=4 {
                for key in pool.iter().filter(|k| k.kind == kind).take(5) {
                    assert_eq!(resident.get(*key).unwrap(), model.get(key).cloned());
                }
                walk_entries(&mut resident, &model, kind, None);
            }
        }
    }
    for kind in 1u32..=4 {
        walk_entries(&mut resident, &model, kind, None);
        assert!(!model_page(&model, kind, None).0.is_empty());
    }
    resident.end();
    assert!(names(t.path()).is_empty());
}
#[test]
fn deletions_and_replacements_keep_exact_pages() {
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

    let t = Temp::new("merge-delete-pages");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(2 << 20);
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

    let tomb = guarded_put(&model, k502, None);
    let batch = vec![tomb];
    assert_eq!(
        records.apply(clone_changes(&batch)).unwrap(),
        EditRecordApply::Applied
    );
    commit_model(&mut model, batch);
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
    records.end();

    let t2 = Temp::new("merge-successor-pages");
    let scratch2 = MergeScratch::local(t2.path().to_path_buf());
    let mut r2 = scratch2.begin(2 << 20);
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
        "successor 1004 must appear after removing a 60 KiB row"
    );
    assert!(successor_page.1);

    // Replace deleted 502 with a small live value (guard sees None).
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
        }
        resident.end();
    }
    assert!(names(t.path()).is_empty());
    assert!(names(t2.path()).is_empty());
    assert!(names(t3.path()).is_empty());
}

/// Exactly full pages must report whether another row follows.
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
        let got = r.entries_after(1, None).unwrap().unwrap();
        assert_eq!(got, model_page(&m, 1, None));
        assert_eq!(got.0.len(), 64);
        assert!(got.1, "resident exact 64 at end has ended=true");
        walk_entries(&mut r, &m, 1, None);
        r.end();
    }

    // 3. 65 rows: first page 64 rows ended=false, second page 1 row ended=true.
    {
        let mut r = scratch.begin(RESIDENT_BYTES);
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

    {
        let mut r = scratch.begin(RESIDENT_BYTES);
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
            commit_model(&mut m, clone_changes(chunk));
        }
        let g_res = resident.entries_after(3, None).unwrap().unwrap();
        assert_eq!(g_res, model_page(&m, 3, None));
        assert_eq!(g_res.0.len(), 16);
        assert_eq!(
            g_res.1, !extra_row,
            "exact byte budget end flag matches remaining rows"
        );
        walk_entries(&mut resident, &m, 3, None);
        resident.end();
    }

    assert!(names(t.path()).is_empty());
}

/// Replacing large packed values with tiny ones, or deleting slots, must
/// release the packed vector allocations even when logical `pending_bytes`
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

#[test]
fn ordered_serial_tail_distinguishes_equal_keys_prefixes_and_kinds() {
    let mut records = MergeRecords::memory(RESIDENT_BYTES);
    let serial = |n: u64| {
        let mut key = [0; 32];
        key[24..].copy_from_slice(&n.to_be_bytes());
        EditRecordKey { kind: 7, key }
    };
    for n in 0..130 {
        let change = EditRecordChange {
            key: serial(n),
            expected: EditRecordExpected::Missing,
            value: Some(vec![n as u8]),
        };
        assert_eq!(
            records.apply(vec![change]).unwrap(),
            EditRecordApply::Applied
        );
    }
    let last = serial(129);
    assert_eq!(records.get(last).unwrap(), Some(vec![129]));
    assert_eq!(records.get(serial(130)).unwrap(), None);
    let prefixed = put_kind(7, 1, vec![200]);
    let full = prefixed.key;
    assert_eq!(records.get(full).unwrap(), None);
    assert_eq!(
        records.apply(vec![prefixed]).unwrap(),
        EditRecordApply::Applied
    );
    assert_eq!(records.get(full).unwrap(), Some(vec![200]));
    assert_eq!(records.get(last).unwrap(), Some(vec![129]));
    assert_eq!(
        records.get(EditRecordKey { kind: 8, ..last }).unwrap(),
        None
    );
    assert_eq!(records.get(serial(63)).unwrap(), Some(vec![63]));
    assert_eq!(
        records.keys_after(7, Some(serial(128).key)).unwrap(),
        vec![last.key, full.key]
    );
}

#[test]
fn ordered_full_windows_check_guards_and_charge_capacity() {
    let batch = |start: u64| {
        (start..start + 64)
            .map(|n| {
                let mut change = put_kind(9, 0, vec![n as u8; n as usize % 7]);
                change.key.key[24..].copy_from_slice(&n.to_be_bytes());
                change
            })
            .collect::<Vec<_>>()
    };
    let mut records = MergeRecords::memory(RESIDENT_BYTES);
    for start in [1, 65] {
        assert_eq!(
            records.apply(batch(start)).unwrap(),
            EditRecordApply::Applied
        );
    }
    assert_eq!(records.work().keys_read, 128);
    assert_eq!(records.work().buffer_hits, 0);
    for change in batch(1).into_iter().chain(batch(65)) {
        assert_eq!(records.get(change.key).unwrap(), change.value);
    }
    assert!(matches!(
        records.apply(batch(128)).unwrap(),
        EditRecordApply::NotApplied { index: 0, .. }
    ));
    let mut denied = batch(129);
    denied[33].expected = EditRecordExpected::ExactBytes(vec![]);
    assert!(matches!(
        records.apply(denied).unwrap(),
        EditRecordApply::NotApplied { index: 33, .. }
    ));
    assert_eq!(records.get(batch(129)[0].key).unwrap(), None);
    let mut short = MergeRecords::memory(900);
    assert!(short.apply(batch(1)).is_err());
    assert_eq!(short.work().pending_allocated_bytes, 0);
    assert!(short.failure().is_some());
    assert!(short.apply(batch(1)).is_err());
}
