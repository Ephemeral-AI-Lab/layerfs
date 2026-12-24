//! #1409: the Saves of one Commit and the readers that continue them hand on
//! the pages they resolved or wrote ([`Storage::carrying_pages`]), so the merge,
//! the logical count and the binding hints rebuild none of them again. The
//! answers, and the refusals, are those of a Store read.
use crate::metadata;
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::tree::inode::apply_inode_values;
use layerfs_content::filesystem::{FilesystemObjects, MAXIMUM_SCRATCH_BYTES};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{ContentResult, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{Storage, StorageError};
use std::sync::Arc;

type Store = Arc<metadata::MemoryMetadata>;

fn handle(metadata: &Store) -> Storage {
    Storage::new(metadata.clone()).unwrap()
}

/// `count` distinct objects of 32 KiB each, stored by a handle of their own.
fn stored(metadata: &Store, count: usize) -> Vec<FinalizedObject> {
    let mut random = 0x1409_aacc_4821_9625u64;
    let objects: Vec<FinalizedObject> = (0..count)
        .map(|_| {
            let bytes: Vec<u8> = (0..4096)
                .flat_map(|_| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    random.to_le_bytes()
                })
                .collect();
            let canonical = layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap();
            FinalizedObject::new(ObjectRole::FileState, canonical).unwrap()
        })
        .collect();
    let storage = handle(metadata);
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    objects
}

fn ids(objects: &[FinalizedObject]) -> Vec<ObjectId> {
    objects.iter().map(FinalizedObject::id).collect()
}

fn bytes(objects: &[FinalizedObject]) -> Vec<Vec<u8>> {
    let canonical = |object: &FinalizedObject| object.canonical().to_vec();
    objects.iter().map(canonical).collect()
}

/// The packs `read` acquires.
fn acquired(metadata: &Store, read: impl FnOnce()) -> usize {
    metadata.acquired_pack_ids.lock().unwrap().clear();
    read();
    metadata.acquired_pack_ids.lock().unwrap().len()
}

#[test]
fn a_finished_save_hands_what_it_resolved_to_its_reader_and_the_next_save() {
    let metadata = Store::default();
    let objects = stored(&metadata, 16);
    let (ids, bytes) = (ids(&objects), bytes(&objects));
    for carried in [true, false] {
        let storage = handle(&metadata);
        let guard = carried.then(|| storage.carrying_pages());
        let save = storage.begin_save().unwrap();
        assert_eq!(save.read_objects(&ids).unwrap(), bytes);
        save.finish().unwrap();
        let reader = acquired(&metadata, || {
            let reader = storage.reader_after_save().unwrap();
            assert_eq!(reader.read_objects(&ids).unwrap(), bytes);
        });
        assert_eq!(reader == 0, carried, "the reader acquired {reader} packs");
        // An ordinary reader takes nothing from the Commit.
        let plain = acquired(&metadata, || {
            assert_eq!(storage.reader().unwrap().read_objects(&ids).unwrap(), bytes);
        });
        assert!(plain > 0);
        let next = acquired(&metadata, || {
            let save = storage.begin_save().unwrap();
            assert_eq!(save.read_objects(&ids).unwrap(), bytes);
            save.finish().unwrap();
        });
        assert_eq!(next == 0, carried, "the next Save acquired {next} packs");
        // The Commit ends: nothing stays with the handle.
        drop(guard);
        let after = acquired(&metadata, || {
            let save = storage.begin_save().unwrap();
            assert_eq!(save.read_objects(&ids).unwrap(), bytes);
        });
        assert!(after > 0, "carried past its Commit");
    }
}

#[test]
fn a_save_that_does_not_finish_hands_on_nothing() {
    let metadata = Store::default();
    let objects = stored(&metadata, 16);
    let storage = handle(&metadata);
    let _guard = storage.carrying_pages();
    let save = storage.begin_save().unwrap();
    save.read_objects(&ids(&objects)).unwrap();
    drop(save);
    let reader = acquired(&metadata, || {
        let reader = storage.reader_after_save().unwrap();
        assert_eq!(
            reader.read_objects(&ids(&objects)).unwrap(),
            bytes(&objects)
        );
    });
    assert!(reader > 0);
}

/// A held publication that is refused, or dropped with an unknown outcome,
/// leaves nothing: its objects are not in the Store.
#[test]
fn a_save_whose_last_publication_does_not_land_hands_on_nothing() {
    let metadata = Store::default();
    let page = of_leaves(pages(&handle(&metadata), None, 1..=40, 0).1);
    for refused in [true, false] {
        let storage = handle(&metadata);
        let _guard = storage.carrying_pages();
        let save = storage.begin_save().unwrap();
        save.accept(page[0].clone()).unwrap();
        let tail = save.finish_prepared().unwrap();
        assert!(tail.publication().is_some());
        // While the tail lives, its reader sees what it holds.
        let held = storage.reader_after_save().unwrap();
        assert_eq!(
            held.read_objects(&ids(&page[..1])).unwrap(),
            bytes(&page[..1])
        );
        drop(held);
        match refused {
            true => tail.refused(),
            false => drop(tail),
        }
        let reader = storage.reader_after_save().unwrap();
        let read = reader.read_objects(&ids(&page[..1]));
        assert!(
            matches!(read, Err(StorageError::ObjectMissing(_))),
            "{read:?}"
        );
    }
}

#[test]
fn a_demand_over_its_budget_is_refused_with_the_figures_of_a_store_read() {
    let metadata = Store::default();
    let objects = stored(&metadata, 8);
    let (all, length) = (ids(&objects), objects[0].canonical_len());
    let storage = handle(&metadata);
    let _guard = storage.carrying_pages();
    let save = storage.begin_save().unwrap();
    save.read_objects(&all[..4]).unwrap();
    save.finish().unwrap();
    let carrying = storage.reader_after_save().unwrap();
    let plain = storage.reader().unwrap();
    // Four objects are carried; each demand mixes them with stored ones or
    // not, under budgets below and above what is carried.
    for demand in [&all[..4], &all[2..8], &all[..], &all[4..]] {
        for budget in [0, length, 3 * length, 5 * length, 8 * length] {
            let answers = [&carrying, &plain]
                .map(|reader| format!("{:?}", reader.read_objects_within(demand, budget)));
            assert!(answers[0] == answers[1], "{} at {budget}", demand.len());
        }
    }
}

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

fn value(serial: u64, version: i64) -> InodeValue {
    InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(&serial.to_le_bytes()),
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 1_700_000_000 + version,
            mtime_nanoseconds: 0,
        }),
    }
}

/// The inode pages that set `serials` to `version` over `base`.
fn pages(
    storage: &Storage,
    base: Option<ObjectId>,
    serials: impl Iterator<Item = u64>,
    version: i64,
) -> (ObjectId, Vec<FinalizedObject>) {
    let reader = storage.reader().unwrap();
    let mut emitted = Emitted::default();
    let changes = serials.map(|serial| Ok((serial, Some(value(serial, version)))));
    let (root, _) = {
        let mut objects = FilesystemObjects::new(&reader, &mut emitted);
        apply_inode_values(&mut objects, base, changes, MAXIMUM_SCRATCH_BYTES).unwrap()
    };
    (root, emitted.0)
}

#[test]
fn a_commits_reader_rebuilds_no_inode_page_the_save_wrote_or_wrote_against() {
    let metadata = Store::default();
    let first = handle(&metadata);
    let (root, base) = pages(&first, None, 1..=2_000, 0);
    store(&first, &base);
    let leaves = of_leaves(base);
    assert!(leaves.len() > 4);
    for carried in [true, false] {
        let storage = handle(&metadata);
        // Every leaf changes, so every one of the base's is a delta base.
        let serials = (1..=2_000).step_by(10);
        let (_, changed) = pages(&storage, Some(root), serials, 1 + i64::from(carried));
        let _guard = carried.then(|| storage.carrying_pages());
        store(&storage, &changed);
        let reader = storage.reader_after_save().unwrap();
        for wanted in [&changed, &leaves] {
            assert_eq!(reader.read_objects(&ids(wanted)).unwrap(), bytes(wanted));
        }
        let records = reader.pooled_read_counters().physical_record_calls;
        assert_eq!(records == 0, carried, "rebuilt from {records} records");
    }
}

/// `count` versions of one inode table of `rows` rows, as the pages each
/// adds: each changes another inode of every `step` rows, and its pages name
/// those before. With 510 rows the first version's values take ordinals under
/// 512 and a later writer's do not: a copy of the first bytes of one is never
/// right for the other.
pub(crate) fn versions(count: i64, rows: u64, step: usize) -> Vec<Vec<FinalizedObject>> {
    let storage = handle(&Store::default());
    let mut root = None;
    let version = |at: i64| {
        let serials = match at {
            0 => (1..=rows).step_by(1),
            _ => (5 + at as u64..=rows).step_by(step),
        };
        let (next, added) = pages(&storage, root, serials, at);
        root = Some(next);
        store(&storage, &added);
        added
    };
    (0..count).map(version).collect()
}

/// Stores `pages` in one Save of `storage`.
fn store(storage: &Storage, pages: &[FinalizedObject]) {
    let save = storage.begin_save().unwrap();
    for page in pages {
        save.accept(page.clone()).unwrap();
    }
    save.finish().unwrap();
}

fn of_leaves(pages: Vec<FinalizedObject>) -> Vec<FinalizedObject> {
    let leaf = |page: &FinalizedObject| page.role() == ObjectRole::InodeLeaf;
    pages.into_iter().filter(leaf).collect()
}

/// A Commit that merges reads the head in a Save of its own, after the one
/// that built it. The head's pages are written against pages the first Save
/// read, and are rebuilt on those: only their own records are read.
#[test]
fn the_next_save_rebuilds_another_commits_pages_on_those_carried() {
    let metadata = Store::default();
    let first = handle(&metadata);
    let (root, base) = pages(&first, None, 1..=2_000, 0);
    store(&first, &base);
    let (_, head) = pages(&first, Some(root), (1..=2_000).step_by(10), 1);
    store(&first, &head);
    let (base, head) = (of_leaves(base), of_leaves(head));
    let records = [true, false].map(|carried| {
        let storage = handle(&metadata);
        let _guard = carried.then(|| storage.carrying_pages());
        let save = storage.begin_save().unwrap();
        assert_eq!(save.read_objects(&ids(&base)).unwrap(), bytes(&base));
        save.finish().unwrap();
        let save = storage.begin_save().unwrap();
        assert_eq!(save.read_objects(&ids(&head)).unwrap(), bytes(&head));
        save.pooled_read_counters().physical_record_calls
    });
    // Each record is read once to find its base and once to apply it.
    let own = 2 * head.len() as u64;
    assert_eq!(records, [own, 2 * own], "of {} leaves", head.len());
}
