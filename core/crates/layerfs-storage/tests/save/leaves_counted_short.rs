//! An inode leaf whose base the Save counts shorter than it is (#1477). Nothing
//! in the product is known to do that, so the Store is changed by hand while the
//! Save goes on: the base is stored twice, whole and at the end of a chain. The
//! Save counts the whole one, and forgets where it lies, because it keeps only
//! so many places; its table keeps the count. Then the Store answers with the
//! place of the other one, and the read of the base finds the long chain.
//! Files and chunks: `tests/encoding/counted_short.rs`.
use crate::race_script::leaf_of;
use crate::unsettled_bases::empty;
use layerfs_content::{
    file::mapping::encode_chunk_object, AdvisoryPredecessors, FinalizedObject, ObjectRole,
};
use layerfs_storage::{
    policy::{StoragePolicy, READ_OBJECT_LIMIT},
    save::PoolCounters,
    Storage,
};

/// The longest chain of leaves the policy of a Store allows.
const CAP: u8 = 8;
/// Rows of a small leaf, and of the largest: eight of these fill the canonical
/// budget of a chain, which so ends before the cap.
const SMALL: u64 = 20;
const FULL: u64 = 100;

/// Version `at` of a leaf: one row more has another value, and the last row
/// one named by `last`.
fn version(rows: u64, at: u8, last: u8) -> FinalizedObject {
    leaf_of(7, rows, |row| match row + 1 == rows {
        true => format!("last {last}"),
        false => format!("{row} {}", row < u64::from(at)),
    })
}
fn on(leaf: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    leaf.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}
fn save(storage: &Storage, objects: impl IntoIterator<Item = FinalizedObject>) -> PoolCounters {
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object).unwrap();
    }
    save.finish().unwrap().pool
}
/// As many objects as make a Save forget the places it keeps: each of those has
/// a second chance before it goes.
pub(crate) fn others() -> Vec<FinalizedObject> {
    (0..3 * READ_OBJECT_LIMIT as u64)
        .map(|nth| encode_chunk_object(&nth.to_le_bytes()).unwrap())
        .map(|bytes| FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap())
        .collect()
}
/// Saves a leaf on a base that is stored `depth` deep and was counted whole.
/// Answers the counts of its Save without those of the leaf that had the base
/// counted; a new handle reads it back.
fn on_base(rows: u64, depth: u8) -> PoolCounters {
    let store = empty();
    let base = version(rows, depth, 0);
    let rewrite = |to| store.state.lock().unwrap().objects.insert(base.id(), to);
    save(&Storage::new(store.clone()).unwrap(), [base.clone()]);
    let whole = store.state.lock().unwrap().objects.remove(&base.id());
    let policy = StoragePolicy::default();
    store.state.lock().unwrap().policy = policy.with_metadata_depth(depth.max(CAP));
    let before = Storage::new(store.clone()).unwrap();
    for at in 0..=depth {
        let leaf = match at {
            0 => version(rows, 0, 0),
            at => on(version(rows, at, 0), &version(rows, at - 1, 0)),
        };
        let pool = save(&before, [leaf]);
        assert_eq!(pool.depths[usize::from(at)], 1, "the chain below");
    }
    let deep = rewrite(whole.unwrap()).unwrap();
    let others = others();
    save(&before, others.iter().cloned());

    store.state.lock().unwrap().policy = policy;
    let storage = Storage::new(store.clone()).unwrap();
    let under_test = storage.begin_save().unwrap();
    under_test
        .accept(on(version(rows, depth, 1), &base))
        .unwrap();
    for other in others {
        under_test.accept(other).unwrap();
    }
    rewrite(deep).unwrap();
    let next = on(version(rows, depth, 2), &base);
    under_test.accept(next.clone()).unwrap();
    let mut pool = under_test.finish().unwrap().pool;
    let fresh = Storage::new(store.clone()).unwrap();
    let read = fresh.reader().unwrap().read_objects(&[next.id()]);
    let read = read.unwrap_or_else(|error| panic!("{depth} deep: {error:?}"));
    assert!(read[0] == next.canonical());
    // A delta names the place its base was read from: not the one counted, or
    // the Save had not forgotten it and nothing here is proved.
    let state = store.state.lock().unwrap();
    let place = state.registrations.iter().find_map(|batch| {
        let mut rows = batch.objects.iter();
        batch.bases[rows.position(|row| row.object_id == next.id())?]
    });
    let read = (deep.pack_id, deep.group_number, deep.record_number);
    assert!(place.is_none_or(|place| place == read), "a kept place");
    pool.delta_leaves -= 1;
    pool.trials -= 1;
    pool.depths[1] -= 1;
    pool
}

#[test]
fn a_leaf_on_a_base_at_the_cap_or_past_it_is_stored_whole() {
    for depth in [CAP, CAP + 1, CAP + 2] {
        let pool = on_base(SMALL, depth);
        assert_eq!(pool.counted_short, 1, "{depth} deep");
        assert_eq!((pool.depths[0], pool.delta_leaves, pool.trials), (1, 0, 0));
    }
}

/// The base is below the cap, but with this leaf the chain is over its budget.
#[test]
fn a_leaf_is_held_to_the_bytes_the_read_of_its_base_found() {
    let leaf = version(FULL, 0, 0).canonical_len();
    let limit = 64 << 10;
    assert!(leaf * usize::from(CAP) <= limit && leaf * usize::from(CAP + 1) > limit);
    let pool = on_base(FULL, CAP - 1);
    assert_eq!((pool.work_exceeded, pool.counted_short), (1, 0));
    assert_eq!((pool.depths[0], pool.delta_leaves, pool.trials), (1, 0, 0));
}

/// A chain every reader reads is used, also on a wrong count.
#[test]
fn a_base_below_the_cap_and_the_budget_is_used_whatever_was_counted() {
    for (rows, depth) in [(SMALL, 1), (SMALL, CAP - 1), (FULL, CAP - 2)] {
        let pool = on_base(rows, depth);
        // Its depth is one more than was counted.
        assert_eq!((pool.depths[1], pool.delta_leaves), (1, 1), "{depth} deep");
        assert_eq!((pool.counted_short, pool.work_exceeded), (0, 0));
    }
}
