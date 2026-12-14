//! A whole file whose base the similarity ring proposed from an earlier Save,
//! and which is stored as a PREFIX record, joins the ring itself (#88), so the
//! next similar file at a new path finds the newest version rather than the
//! first. A proposal of the same Save's own objects (an Init of many similar
//! files) admits nothing, so such a Save proposes, seals and records exactly
//! what it did before: only FULL winners. An object whose declared base was
//! used never enters the ring. Chains grown this way stay
//! bounded: a proposal whose chain cannot take the new file within the work
//! budgets is re-based onto that chain's root (#89), never stored FULL.
use crate::metadata;
use crate::support;

use layerfs_content::{
    filesystem::{
        root::scope_for_seed,
        tree::{
            attribute::PortableMetadata,
            inode::{encode_inode_page, InodePage},
        },
    },
    inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    object::codec::encode_bytes_object,
    AdvisoryPredecessors, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{Storage, StoragePolicy, WriteOutcome};
use metadata::MemoryMetadata;
use std::sync::Arc;

/// `len` bytes of noise with the byte at `version * 7` changed: every version
/// differs from every other in a byte or two.
fn version(len: usize, version: usize) -> Vec<u8> {
    let mut raw = support::noise(len);
    raw[version * 7] ^= 0x5a;
    raw
}

fn seeded_file(seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed;
    (0..1024)
        .map(|_| {
            state ^= state.wrapping_shl(7);
            state ^= state.wrapping_shr(9);
            state ^= state.wrapping_shl(8);
            state as u8
        })
        .collect()
}

fn object(raw: &[u8], base: Option<ObjectId>) -> FinalizedObject {
    let object =
        FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(raw)).unwrap();
    match base {
        Some(base) => object.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap()),
        None => object,
    }
}

fn store() -> Arc<MemoryMetadata> {
    let metadata = Arc::new(MemoryMetadata::default());
    metadata.state.lock().unwrap().policy = StoragePolicy::default();
    metadata
}

/// Saves each object in its own Save on a fresh handle, so every selection
/// reads the ring back from the Store.
fn save_each(metadata: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) -> Vec<WriteOutcome> {
    objects
        .iter()
        .map(|object| {
            let storage = Storage::new(metadata.clone()).unwrap();
            let save = storage.begin_save().unwrap();
            save.accept(object.clone()).unwrap();
            save.finish().unwrap()
        })
        .collect()
}

fn depth(outcome: &WriteOutcome) -> usize {
    let depths = outcome.delta.whole_file_depths;
    assert_eq!(depths.iter().sum::<u64>(), 1, "{outcome:?}");
    depths.iter().position(|n| *n == 1).unwrap()
}

fn ring_ids(metadata: &MemoryMetadata) -> Vec<ObjectId> {
    let state = metadata.state.lock().unwrap();
    let mut rows: Vec<_> = state.signatures.values().collect();
    rows.sort_by_key(|row| row.stamp);
    rows.iter().map(|row| row.object_id).collect()
}

fn assert_reads_back(metadata: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) {
    let storage = Storage::new(metadata.clone()).unwrap();
    let reader = storage.reader().unwrap();
    for object in objects {
        assert_eq!(
            reader.read_objects(&[object.id()]).unwrap(),
            vec![object.canonical().to_vec()]
        );
    }
}

#[test]
fn a_third_version_at_a_new_path_deltas_against_the_second_not_the_first() {
    // No version declares a predecessor: each is a new file at a new path.
    let metadata = store();
    let objects: Vec<_> = (0..3)
        .map(|v| object(&version(8 * 1024, v), None))
        .collect();
    let outcomes = save_each(&metadata, &objects);
    // v1 is FULL; v2 is a delta on v1 found by the ring; v3 is found by the ring
    // too and sits at depth two, so its base is v2 (depth one), not v1.
    assert_eq!(outcomes.iter().map(depth).collect::<Vec<_>>(), [0, 1, 2]);
    for outcome in &outcomes[1..] {
        assert_eq!(outcome.prefix_records, 1, "{outcome:?}");
        assert_eq!(outcome.delta.trials, 1, "{outcome:?}");
    }
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    assert_eq!(
        ring_ids(&metadata),
        ids,
        "every ring-based winner joins the ring"
    );
    assert_reads_back(&metadata, &objects);
}

#[test]
fn a_file_stored_against_its_declared_base_does_not_enter_the_ring() {
    let metadata = store();
    let first = object(&version(8 * 1024, 0), None);
    let second = object(&version(8 * 1024, 1), Some(first.id()));
    let outcomes = save_each(&metadata, &[first.clone(), second.clone()]);
    assert_eq!(outcomes.iter().map(depth).collect::<Vec<_>>(), [0, 1]);
    assert_eq!(ring_ids(&metadata), vec![first.id()]);
    assert_reads_back(&metadata, &[first, second]);
}

#[test]
fn a_ring_chain_over_the_budget_re_bases_onto_its_root_instead_of_storing_full() {
    // 100 KiB versions at new paths: the 512 KiB canonical budget takes a chain
    // of five. The sixth's proposal, the newest version, cannot take it, so the
    // one trial runs against that chain's root; the seventh chains on the sixth.
    let metadata = store();
    let objects: Vec<_> = (0..7)
        .map(|v| object(&version(100 * 1024, v), None))
        .collect();
    let outcomes = save_each(&metadata, &objects);
    assert_eq!(
        outcomes.iter().map(depth).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 1, 2]
    );
    for (index, outcome) in outcomes.iter().enumerate() {
        assert_eq!(
            outcome.full_records,
            u64::from(index == 0),
            "{index}: {outcome:?}"
        );
        assert_eq!(outcome.delta.work_exceeded, 0, "{index}: {outcome:?}");
        assert_eq!(
            outcome.delta.rebased,
            u64::from(index == 5),
            "{index}: {outcome:?}"
        );
        assert_eq!(
            outcome.delta.trials,
            u64::from(index > 0),
            "{index}: {outcome:?}"
        );
    }
    assert_reads_back(&metadata, &objects);
}

#[test]
fn an_init_of_similar_files_in_one_save_admits_only_full_winners() {
    // Thirty similar files at new paths, all in one Save, as a `project init`
    // offers them: every ring proposal is an object of this Save.
    let metadata = store();
    let objects: Vec<_> = (0..30)
        .map(|v| object(&version(8 * 1024, v), None))
        .collect();
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    // The first is FULL and every other one is a delta on it: no PREFIX winner
    // ever became a proposal, so nothing pending beyond the FULL winner was
    // proposed or sealed early, exactly as before ring admission existed.
    let depths = outcome.delta.whole_file_depths;
    assert_eq!((depths[0], depths[1]), (1, 29), "{outcome:?}");
    assert_eq!(depths[2..].iter().sum::<u64>(), 0, "{outcome:?}");
    assert_eq!(outcome.full_records, 1, "{outcome:?}");
    // The ring holds the FULL winner only.
    assert_eq!(ring_ids(&metadata), vec![objects[0].id()]);
    assert_reads_back(&metadata, &objects);

    // The next Save, at a new path, proposes from the earlier Save and is
    // admitted, so lineage across Saves still advances.
    let next = object(&version(8 * 1024, 30), None);
    let outcome = save_each(&metadata, std::slice::from_ref(&next)).remove(0);
    assert_eq!(depth(&outcome), 1, "{outcome:?}");
    assert_eq!(ring_ids(&metadata), vec![objects[0].id(), next.id()]);
}

#[test]
fn a_packed_inode_can_reference_a_same_wave_ring_delta() {
    let metadata = store();
    let files: Vec<_> = (0..2)
        .map(|v| object(&version(8 * 1024, v), None))
        .collect();
    let reference = files[1].id();
    let canonical = encode_inode_page(&InodePage::Leaf {
        entries: vec![(
            2,
            InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: reference,
                metadata_root: InodeMetadata::Inline(PortableMetadata {
                    mode: 0o644,
                    mtime_seconds: 0,
                    mtime_nanoseconds: 0,
                }),
            },
        )],
    })
    .unwrap();
    let inode = layerfs_telemetry::timer::Timing::disabled("admission", |scope| {
        FinalizedObject::admit(
            ObjectId::for_bytes(&canonical),
            ObjectRole::InodeLeaf,
            canonical,
            StoragePolicy::default().construction(),
            scope_for_seed([13; 32]),
            scope.child("inode"),
        )
    })
    .0
    .unwrap();
    assert_eq!(inode.references(), &[reference]);

    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for file in &files {
        save.accept(file.clone()).unwrap();
    }
    save.accept(inode.clone()).unwrap();
    // Fill the ordinary pack queue behind the inode so it is ready before
    // the end of this preparation wave.
    for bytes in support::noise(512 * 1024).chunks(32 * 1024) {
        let filler =
            FinalizedObject::new(ObjectRole::FileState, encode_bytes_object(bytes).unwrap())
                .unwrap();
        save.accept(filler).unwrap();
    }
    let outcome = save.finish().unwrap();
    assert_eq!(outcome.delta.whole_file_depths[1], 1, "{outcome:?}");
    assert_reads_back(&metadata, &files);
    assert_reads_back(&metadata, &[inode]);
}

#[test]
fn a_winner_admitted_in_a_save_is_never_proposed_back_to_that_save() {
    // Two similar files A and B, each with a new version per Commit at a new
    // path. B's first version is a delta on A's, inside one Save, so B starts
    // with no ring entry of its own.
    let a = |v: usize| version(8 * 1024, v);
    let b = |v: usize| {
        let mut raw = version(8 * 1024, v);
        raw[6_000 + v] ^= 0x33;
        raw
    };
    let metadata = store();
    let first = [object(&a(0), None), object(&b(0), None)];
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &first {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    assert_eq!(ring_ids(&metadata), vec![first[0].id()]);
    // Second Commit: A's next version is admitted (its proposal is from the
    // first Save). B's proposal would be that pending admission; it is answered
    // by A's first version instead, so both are depth one and the Save seals no
    // early pack.
    let second = [object(&a(1), None), object(&b(1), None)];
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &second {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    let depths = outcome.delta.whole_file_depths;
    assert_eq!(
        (depths[1], depths[2..].iter().sum::<u64>()),
        (2, 0),
        "{outcome:?}"
    );
    assert_eq!(outcome.packs, 1, "{outcome:?}");
    // Both second versions joined the ring, so B's own lineage starts here.
    assert_eq!(
        ring_ids(&metadata),
        vec![first[0].id(), second[0].id(), second[1].id()]
    );
    let mut all = first.to_vec();
    all.extend(second);
    assert_reads_back(&metadata, &all);
}

#[test]
fn a_remapped_proposal_evicted_in_the_same_save_does_not_admit_the_winner() {
    const RING_SLOTS: usize = 8_192;

    let metadata = store();
    let first = object(&version(1024, 0), None);
    save_each(&metadata, std::slice::from_ref(&first));

    let second = object(&version(1024, 1), None);
    let third = object(&version(1024, 2), None);
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(second.clone()).unwrap();
    for seed in 0..RING_SLOTS - 1 {
        save.accept(object(&seeded_file(seed as u64), None))
            .unwrap();
    }
    save.accept(third.clone()).unwrap();
    let outcome = save.finish().unwrap();

    assert!(outcome.prefix_records >= 2, "{outcome:?}");
    let ids = ring_ids(&metadata);
    assert!(!ids.contains(&first.id()), "the original was evicted");
    assert!(ids.contains(&second.id()), "its newer delta remains");
    assert!(
        !ids.contains(&third.id()),
        "a winner whose remapped proposal was evicted stays out of the ring"
    );
    assert_reads_back(&metadata, &[first, second, third]);
}
