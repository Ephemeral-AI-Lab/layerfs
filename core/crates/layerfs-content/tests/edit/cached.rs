//! The bounded write-back record cache: the same records, results and canonical
//! output as the provider alone, below and above its budget.
use crate::support;
use layerfs_content::{
    apply_edits, apply_edits_backed, CachedEditBacking, ConstructedFile, ConstructionPolicy,
    ContentError, ContentResult, Edit, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, EditRequest, IndexedEditBacking, ObjectId, EDIT_RECORD_CACHE_BYTES,
};
use std::collections::BTreeMap;
use support::{
    build_file, disabled_scope,
    edit_runs::Backing,
    edits::{Edits, Parts},
    noise, MemoryStore,
};

/// Budgets from "nothing fits" to the product's.
const BUDGETS: [usize; 5] = [0, 4 * 1024, 32 * 1024, 256 * 1024, EDIT_RECORD_CACHE_BYTES];

struct Case {
    store: MemoryStore,
    root: ObjectId,
    edits: Edits,
    source: Parts,
}
/// Scattered small rewrites with length changes and one large insert, so the
/// edit holds node drafts, page drafts and repeated reference transitions.
fn case() -> Case {
    let base = noise(12 * 1024 * 1024 + 71);
    let (store, built) = build_file(&base);
    let mut edits = Vec::new();
    let mut source = Parts::new();
    // Current-result coordinates: each start includes the earlier shifts.
    let mut shift = 0_i64;
    for index in 0..120_u64 {
        let start = (7_000 + index * 100_000).checked_add_signed(shift).unwrap();
        let (edit, bytes) = match index % 40 {
            13 => (Edit::insert(start, 5_000), noise(5_000)),
            27 => (Edit::delete(start, start + 9_000), Vec::new()),
            _ => (
                Edit::overwrite(start, start + 4_096),
                vec![index as u8; 4_096],
            ),
        };
        shift += edit.replacement_len() as i64 - edit.removed_len() as i64;
        edits.push(edit);
        source.push(bytes);
    }
    let end = (base.len() as u64).checked_add_signed(shift).unwrap();
    edits.push(Edit::insert(end, 5 * 1024 * 1024));
    source.push(noise(5 * 1024 * 1024));
    let edits = Edits::new(base.len() as u64, edits).unwrap();
    Case {
        store,
        root: built.root,
        edits,
        source,
    }
}
fn backed(
    case: &Case,
    consumer: &mut MemoryStore,
    backing: &mut dyn IndexedEditBacking,
) -> ContentResult<ConstructedFile> {
    let policy = ConstructionPolicy::frozen_default();
    disabled_scope(|scope| {
        apply_edits_backed(
            policy,
            &policy.capacities(),
            &case.store,
            EditRequest {
                root: case.root,
                edits: &case.edits,
                source: &case.source,
            },
            consumer,
            backing,
            scope.child("backed"),
        )
    })
}

#[test]
fn every_budget_emits_the_same_objects_in_the_same_order() {
    let case = case();
    let policy = ConstructionPolicy::frozen_default();
    let mut memory = MemoryStore::new();
    let expected = disabled_scope(|scope| {
        apply_edits(
            policy,
            &policy.capacities(),
            &case.store,
            EditRequest {
                root: case.root,
                edits: &case.edits,
                source: &case.source,
            },
            &mut memory,
            scope.child("memory"),
        )
    })
    .unwrap();
    let mut direct = Backing::default();
    let mut emitted = MemoryStore::new();
    backed(&case, &mut emitted, &mut direct).unwrap();
    assert_eq!(emitted.order(), memory.order());
    let mut jobs = Vec::new();
    for budget in BUDGETS {
        let mut provider = Backing::default();
        let mut consumer = MemoryStore::new();
        let (result, work) = {
            let mut cache = CachedEditBacking::new(&mut provider, budget);
            let result = backed(&case, &mut consumer, &mut cache).unwrap();
            (result, cache.work())
        };
        assert_eq!(
            (result.root, result.logical_len, result.counters),
            (expected.root, expected.logical_len, expected.counters),
            "budget {budget}"
        );
        assert_eq!(consumer.order(), memory.order(), "budget {budget}");
        assert_eq!(consumer.canonical_bytes(), memory.canonical_bytes());
        for (id, _) in memory.order() {
            assert_eq!(consumer.canonical(*id), memory.canonical(*id));
        }
        // One batch of keys, values and slots can stand above the budget.
        assert!(
            work.peak_bytes <= budget + 128 * 1024,
            "budget {budget}: {work:?}"
        );
        assert!(provider.max_bytes <= 65_536);
        jobs.push((provider.calls, work));
    }
    // Small budgets do spill and read back.
    for (_, work) in &jobs[..3] {
        assert!(work.written_changes > 0 && work.loads > 0, "{work:?}");
    }
    // Everything fits: only the scope marker reaches the provider.
    let (all, kept) = jobs[BUDGETS.len() - 1];
    assert_eq!(all, 3);
    assert_eq!(
        (kept.written_changes, kept.loads, kept.written_batches),
        (0, 0, 0)
    );
    assert!(kept.peak_bytes > 32 * 1024, "{kept:?}");
    assert!(direct.calls > 100 * all, "{}", direct.calls);
}

#[test]
fn a_scope_another_edit_used_is_refused_through_a_fresh_cache() {
    let case = case();
    let mut provider = Backing::default();
    let mut first = MemoryStore::new();
    backed(
        &case,
        &mut first,
        &mut CachedEditBacking::new(&mut provider, EDIT_RECORD_CACHE_BYTES),
    )
    .unwrap();
    let mut second = MemoryStore::new();
    assert_eq!(
        backed(
            &case,
            &mut second,
            &mut CachedEditBacking::new(&mut provider, EDIT_RECORD_CACHE_BYTES),
        )
        .unwrap_err(),
        ContentError::ProviderFailure {
            what: "edit backing precondition"
        }
    );
    assert!(second.is_empty());
}

fn key(kind: u32, number: u64) -> EditRecordKey {
    let mut key = [0; 32];
    // Node kinds count upwards; page kinds are spread like digests.
    let number = if kind % 2 == 0 {
        number.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    } else {
        number
    };
    key[24..].copy_from_slice(&number.to_be_bytes());
    EditRecordKey { kind, key }
}

/// A random sequence of the port's own calls, answered identically by the
/// provider alone and by a cache over another one at every budget.
#[test]
fn cached_and_spilled_records_answer_as_the_provider_alone() {
    for budget in [0, 600, 4 * 1024, 48 * 1024, EDIT_RECORD_CACHE_BYTES] {
        let mut plain = Backing::default();
        let mut provider = Backing::default();
        let mut cache = CachedEditBacking::new(&mut provider, budget);
        let mut state = 0x1234_5678_9abc_def1_u64 ^ budget as u64;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut live = BTreeMap::<EditRecordKey, Vec<u8>>::new();
        let mut numbers = 0;
        for step in 0..6_000 {
            let kind = 1 + next(9) as u32;
            // Mostly keys already seen, sometimes a new one.
            let number = if next(4) == 0 {
                numbers += 1;
                numbers
            } else {
                next(numbers + 1)
            };
            let key = key(kind, number);
            match next(8) {
                0 => assert_eq!(cache.get(key).unwrap(), plain.get(key).unwrap()),
                1 => assert_eq!(cache.contains(key).unwrap(), plain.contains(key).unwrap()),
                2 => {
                    let excluded = (next(2) == 0).then_some(key.key);
                    assert_eq!(
                        cache.first_keys(kind, excluded).unwrap(),
                        plain.first_keys(kind, excluded).unwrap(),
                        "budget {budget} step {step} kind {kind}"
                    );
                }
                _ => {
                    let mut keys = vec![key];
                    let other = EditRecordKey {
                        kind: 1 + next(9) as u32,
                        ..key
                    };
                    if other != key {
                        keys.push(other);
                    }
                    keys.sort_unstable();
                    let changes: Vec<_> = keys
                        .into_iter()
                        .map(|key| {
                            let value = match next(5) {
                                0 => None,
                                1 => Some(Vec::new()),
                                2 => Some(vec![step as u8; 8]),
                                3 => Some(vec![step as u8; 51]),
                                _ => Some(vec![step as u8; 200 + next(6_000) as usize]),
                            };
                            EditRecordChange {
                                key,
                                expected: live
                                    .get(&key)
                                    .map_or(EditRecordExpected::Missing, |old| {
                                        EditRecordExpected::ExactBytes(old.clone())
                                    }),
                                value,
                            }
                        })
                        // The port refuses to delete what is not there.
                        .filter(|change| {
                            change.value.is_some()
                                || matches!(change.expected, EditRecordExpected::ExactBytes(_))
                        })
                        .collect();
                    for change in &changes {
                        match &change.value {
                            Some(value) => live.insert(change.key, value.clone()),
                            None => live.remove(&change.key),
                        };
                    }
                    let copy = changes
                        .iter()
                        .map(|change| EditRecordChange {
                            key: change.key,
                            expected: match &change.expected {
                                EditRecordExpected::Missing => EditRecordExpected::Missing,
                                EditRecordExpected::ExactBytes(value) => {
                                    EditRecordExpected::ExactBytes(value.clone())
                                }
                            },
                            value: change.value.clone(),
                        })
                        .collect();
                    assert_eq!(cache.apply(changes).unwrap(), EditRecordApply::Applied);
                    assert_eq!(plain.apply(copy).unwrap(), EditRecordApply::Applied);
                }
            }
        }
        for (key, value) in &live {
            assert_eq!(cache.get(*key).unwrap().as_ref(), Some(value));
        }
        let work = cache.work();
        assert!(work.peak_bytes <= budget + 64 * 1024, "{budget}: {work:?}");
        assert_eq!(
            work.written_changes == 0,
            budget == EDIT_RECORD_CACHE_BYTES,
            "{budget}: {work:?}"
        );
        // A refused precondition reports the same deciding record, then ends.
        let (&held, value) = live.iter().next().unwrap();
        let wrong = || {
            vec![EditRecordChange {
                key: held,
                expected: EditRecordExpected::Missing,
                value: Some(Vec::new()),
            }]
        };
        let refused = cache.apply(wrong()).unwrap();
        assert_eq!(refused, plain.apply(wrong()).unwrap());
        assert_eq!(
            refused,
            EditRecordApply::NotApplied {
                index: 0,
                key: held,
                actual: Some(value.clone())
            }
        );
        assert!(cache.get(held).is_err() && cache.contains(held).is_err());
    }
}

/// A provider that refuses every write after the scope marker.
#[derive(Default)]
struct Full {
    calls: usize,
}
impl IndexedEditBacking for Full {
    fn contains(&mut self, _: EditRecordKey) -> ContentResult<bool> {
        self.calls += 1;
        Ok(false)
    }
    fn get(&mut self, _: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.calls += 1;
        Ok(None)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.calls += 1;
        if changes.iter().all(|change| change.key.kind == 10) {
            return Ok(EditRecordApply::Applied);
        }
        Err(ContentError::ProviderFailure { what: "full" })
    }
    fn first_keys(&mut self, _: u32, _: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.calls += 1;
        Ok(Vec::new())
    }
}

#[test]
fn a_refused_spill_keeps_its_cause_and_ends_without_another_job() {
    let case = case();
    let mut provider = Full::default();
    let mut consumer = MemoryStore::new();
    let mut cache = CachedEditBacking::new(&mut provider, 16 * 1024);
    assert_eq!(
        backed(&case, &mut consumer, &mut cache).unwrap_err(),
        ContentError::ProviderFailure { what: "full" }
    );
    assert_eq!(
        cache.get(key(1, 1)).unwrap_err(),
        ContentError::ProviderFailure {
            what: "edit record cache terminal"
        }
    );
    assert_eq!(cache.work().written_batches, 0);
    // The scope marker and the one refused batch.
    assert_eq!(provider.calls, 2);
}
