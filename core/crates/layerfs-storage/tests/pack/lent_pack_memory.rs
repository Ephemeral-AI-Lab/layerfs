//! The pack cache makes room before a whole pack is read and lends the memory
//! of the body that leaves for it: never beyond the cache's bound, never the
//! pack's own former body, never one that somebody still holds.
use layerfs_content::ObjectId;
use layerfs_storage::{
    encoding::{PackAcquisition, PackCache},
    location::{ObjectLocation, SignatureRow, Source},
    pack::{assemble, build_group, layout::PackLane},
    policy, StorageError, StorageResult,
};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

/// Packs from this number on are an eighth as long. Eight of the others fill
/// the cache's 2 MiB.
const SHORT: i64 = 100;

/// Pack `id`: eight groups of bytes that no other pack has.
fn pack(id: i64) -> Vec<u8> {
    let length = if id < SHORT { 32_000 } else { 4_000 };
    let groups: Vec<_> = (0..8)
        .map(|_| build_group(PackLane::Ordinary, &[vec![id as u8; length]], None).unwrap())
        .collect();
    assemble(PackLane::Ordinary, &groups).unwrap()
}

/// Reads packs whole, into the memory it is lent, and records what that held.
#[derive(Default)]
struct Packs {
    lent: RefCell<Vec<Option<Vec<u8>>>>,
    fails: Cell<bool>,
    /// The pack whose body a reader holds as well, as a Save holds what it
    /// published, and that body.
    shared: i64,
    held: RefCell<Option<Arc<Vec<u8>>>>,
}
impl Source for Packs {
    fn location(&self, _: ObjectId, _: i64) -> StorageResult<Option<ObjectLocation>> {
        Err(StorageError::Integrity("unexpected fixture query"))
    }
    fn pack_bytes(&self, _: i64) -> StorageResult<Vec<u8>> {
        Err(StorageError::Integrity("unexpected whole route"))
    }
    fn acquire_groups_lending(
        &self,
        id: i64,
        _: &[usize],
        _: bool,
        lend: &mut dyn FnMut(usize) -> Option<Vec<u8>>,
    ) -> StorageResult<PackAcquisition> {
        let body = pack(id);
        let lent = lend(body.len());
        self.lent.borrow_mut().push(lent.clone());
        let mut memory = lent.unwrap_or_default();
        memory.clear();
        memory.extend_from_slice(&body);
        if self.fails.get() {
            return Err(StorageError::Integrity("fixture read"));
        }
        let body = Arc::new(memory);
        if id == self.shared {
            *self.held.borrow_mut() = Some(Arc::clone(&body));
        }
        Ok(PackAcquisition::Whole { info: None, body })
    }
    fn inode_values(&self, _: &[u32]) -> StorageResult<Vec<[u8; 73]>> {
        Err(StorageError::Integrity("unexpected fixture query"))
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Err(StorageError::Integrity("unexpected fixture query"))
    }
    fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
        Err(StorageError::Integrity("unexpected fixture query"))
    }
}

fn read(cache: &mut PackCache, source: &Packs, ids: impl IntoIterator<Item = i64>) {
    for id in ids {
        cache.acquire_groups(source, id, &[0]).unwrap();
        assert!(cache.retained_bytes() <= policy::DEPENDENCY_PACK_CACHE_BYTES);
    }
}

#[test]
fn a_full_cache_lends_the_memory_of_the_pack_that_leaves() {
    let (source, mut cache) = (Packs::default(), PackCache::new());
    read(&mut cache, &source, 1..=20);
    let lent = source.lent.take();
    assert!(lent[..8].iter().all(Option::is_none));
    for (left, memory) in (1..).zip(&lent[8..]) {
        assert_eq!(memory.as_ref(), Some(&pack(left)));
    }
    assert_eq!(cache.work().evictions, 12);
    // Pack 1 again: it left long ago, and is lent another pack's memory. Else a
    // provider that filled too little would pass the digest with what was there.
    read(&mut cache, &source, [1]);
    assert_eq!(source.lent.take(), [Some(pack(13))]);
}

/// A slice out of the cache borrows it, so none is left when it makes room. A
/// reader that shares a body holds it by its reference count.
#[test]
fn a_slice_that_a_reader_still_holds_keeps_its_bytes() {
    let source = Packs {
        shared: 1,
        ..Packs::default()
    };
    let mut cache = PackCache::new();
    read(&mut cache, &source, 1..=8);
    let body = source.held.take().unwrap();
    let slice = &body[1_000..200_000];
    // Pack 1 leaves for pack 9, which gets memory of its own. Pack 2 leaves for
    // pack 10, which overwrites it.
    read(&mut cache, &source, 9..=10);
    assert!(!cache.contains_key(&1) && !cache.contains_key(&2));
    assert_eq!(source.lent.take()[8..], [None, Some(pack(2))]);
    assert_eq!(slice, &pack(1)[1_000..200_000]);
}

#[test]
fn a_much_shorter_pack_is_not_lent_long_memory() {
    let (source, mut cache) = (Packs::default(), PackCache::new());
    read(&mut cache, &source, (1..=8).chain([SHORT, SHORT + 1]));
    assert!(source.lent.take().iter().all(Option::is_none));
    assert_eq!(cache.work().evictions, 1);
}

#[test]
fn a_failed_read_has_only_made_room() {
    let (source, mut cache) = (Packs::default(), PackCache::new());
    read(&mut cache, &source, 1..=8);
    source.fails.set(true);
    assert!(cache.acquire_groups(&source, 9, &[0]).is_err());
    source.fails.set(false);
    assert!(!cache.contains_key(&1) && !cache.contains_key(&9));
    assert!((2..=8).all(|id| cache.contains_key(&id)));
    source.lent.take();
    read(&mut cache, &source, [9]);
    assert_eq!(source.lent.take(), [None]);
    assert_eq!(cache.work().evictions, 1);
}
