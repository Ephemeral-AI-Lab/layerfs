//! The reader that continues a Save, and the next Save of the handle, find the
//! packs and decoded groups the finished Save read
//! ([`layerfs_storage::policy::KEPT_READ_BYTES`]): small Commits write against
//! the same few packs again and again. Answers and refusals are those of a
//! Store read; what stays is bounded and can be dropped.
use crate::metadata;
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::policy::KEPT_READ_BYTES;
use layerfs_storage::{Storage, StorageError};
use std::sync::Arc;

type Store = Arc<metadata::MemoryMetadata>;

fn handle(metadata: &Store) -> Storage {
    Storage::new(metadata.clone()).unwrap()
}

/// `count` distinct objects of `length` random bytes, each stored in a pack
/// of its own.
fn stored(metadata: &Store, count: usize, length: usize) -> Vec<FinalizedObject> {
    let mut random = 0x412_ca11_0000_0001u64 + length as u64;
    let storage = handle(metadata);
    (0..count)
        .map(|_| {
            let bytes: Vec<u8> = (0..length / 8)
                .flat_map(|_| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    random.to_le_bytes()
                })
                .collect();
            let canonical = layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap();
            let object = FinalizedObject::new(ObjectRole::FileState, canonical).unwrap();
            let save = storage.begin_save().unwrap();
            save.accept(object.clone()).unwrap();
            save.finish().unwrap();
            object
        })
        .collect()
}

fn ids(objects: &[FinalizedObject]) -> Vec<ObjectId> {
    objects.iter().map(FinalizedObject::id).collect()
}

fn bytes(objects: &[FinalizedObject]) -> Vec<Vec<u8>> {
    let canonical = |object: &FinalizedObject| object.canonical().to_vec();
    objects.iter().map(canonical).collect()
}

/// The packs a Save of `storage` that reads `objects` acquires.
fn saved(metadata: &Store, storage: &Storage, objects: &[FinalizedObject], done: bool) -> usize {
    metadata.acquired_pack_ids.lock().unwrap().clear();
    let save = storage.begin_save().unwrap();
    assert_eq!(save.read_objects(&ids(objects)).unwrap(), bytes(objects));
    if done {
        save.finish().unwrap();
    }
    metadata.acquired_pack_ids.lock().unwrap().len()
}

#[test]
fn a_save_reads_no_pack_the_last_one_left() {
    let metadata = Store::default();
    let objects = stored(&metadata, 4, 8 * 1024);
    let storage = handle(&metadata);
    assert_eq!(saved(&metadata, &storage, &objects, true), 4);
    assert_eq!(saved(&metadata, &storage, &objects, true), 0);
    // Another handle, and an owner that keeps nothing, read them again.
    assert_eq!(saved(&metadata, &handle(&metadata), &objects, true), 4);
    storage.forget_reads();
    assert_eq!(saved(&metadata, &storage, &objects, true), 4);
    // A Save that does not finish drops what it had.
    assert_eq!(saved(&metadata, &storage, &objects, false), 0);
    assert_eq!(saved(&metadata, &storage, &objects, true), 4);
}

#[test]
fn the_reader_after_a_save_finds_its_packs_and_hands_them_on() {
    let metadata = Store::default();
    let objects = stored(&metadata, 4, 8 * 1024);
    let storage = handle(&metadata);
    let read = |reader: layerfs_storage::read::Reader<'_>, hands_on: bool| {
        metadata.acquired_pack_ids.lock().unwrap().clear();
        let answer = reader.read_objects(&ids(&objects)).unwrap();
        assert_eq!(answer, bytes(&objects));
        if hands_on {
            reader.leave();
        }
        metadata.acquired_pack_ids.lock().unwrap().len()
    };
    // The Save reads two packs, its reader the other two, the next Save none.
    assert_eq!(saved(&metadata, &storage, &objects[..2], true), 2);
    assert_eq!(read(storage.reader_after_save().unwrap(), true), 2);
    assert_eq!(saved(&metadata, &storage, &objects, true), 0);
    // Any other reader starts empty and takes nothing away.
    assert_eq!(read(storage.reader().unwrap(), false), 4);
    // One that ends otherwise, as after a failure, leaves nothing.
    assert_eq!(read(storage.reader_after_save().unwrap(), false), 0);
    assert_eq!(saved(&metadata, &storage, &objects, true), 4);
}

#[test]
fn what_a_save_leaves_is_bounded_and_the_last_used() {
    let metadata = Store::default();
    let length = KEPT_READ_BYTES / 5;
    let objects = stored(&metadata, 12, length);
    let storage = handle(&metadata);
    assert_eq!(saved(&metadata, &storage, &objects, true), 12);
    // A pack is a little longer than the object in it: four fit in the
    // bound, and they are the last four read.
    assert_eq!(saved(&metadata, &storage, &objects[8..], true), 0);
    assert_eq!(saved(&metadata, &storage, &objects[..4], true), 4);
    assert_eq!(saved(&metadata, &storage, &objects[7..8], true), 1);
}

#[test]
fn what_a_save_left_answers_only_what_the_store_still_names() {
    let metadata = Store::default();
    let objects = stored(&metadata, 2, 8 * 1024);
    let storage = handle(&metadata);
    saved(&metadata, &storage, &objects, true);
    let missing = ObjectId::for_bytes(b"not stored");
    let save = storage.begin_save().unwrap();
    let read = save.read_objects(&[ids(&objects)[0], missing]);
    assert!(
        matches!(read, Err(StorageError::ObjectMissing(id)) if id == missing),
        "{read:?}"
    );
}
