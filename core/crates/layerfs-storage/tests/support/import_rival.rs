//! An import's Save beside another writer that stores the same files just
//! before one of its publications (layerfs-project#544), over any provider.
use layerfs_content::{
    file::encode_whole_file_payload, object::codec::encode_bytes_object, AdvisoryPredecessors,
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    location::{InodeValueRow, LocatedChains, LocatedObject, SignatureRow},
    policy::{self, StoragePolicy},
    port::*,
    Storage, StorageError,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

type Provider = Arc<dyn PackPersistence>;
type Done = Result<(), PersistenceError>;

/// Runs `rival` before one publication, and counts its other calls and what
/// each publication lost.
struct Beside {
    inner: Provider,
    /// How many publications go before the rival's.
    at: usize,
    rival: Box<dyn Fn() + Send + Sync>,
    lost: Mutex<Vec<usize>>,
    calls: Mutex<BTreeMap<&'static str, usize>>,
}
impl Beside {
    fn send(
        &self,
        send: impl FnOnce() -> Result<Published, PersistenceError>,
    ) -> Result<Published, PersistenceError> {
        if self.lost.lock().unwrap().len() == self.at {
            (self.rival)();
        }
        let answer = send()?;
        self.lost.lock().unwrap().push(answer.lost.len());
        Ok(answer)
    }
}
macro_rules! forward {
    ($(fn $name:ident(&self $(, $arg:ident: $kind:ty)*) -> $out:ty;)*) => {
        $(fn $name(&self $(, $arg: $kind)*) -> $out {
            *self.calls.lock().unwrap().entry(stringify!($name)).or_default() += 1;
            self.inner.$name($($arg),*)
        })*
    };
}
#[rustfmt::skip]
impl PackPersistence for Beside {
    forward! {
        fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
        fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Done;
        fn locate_chains(&self, roots: &[ObjectId], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains) -> Done;
        fn locate_chains_with_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>) -> Done;
        fn locate_chains_with_all_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>, groups: Option<GroupTaker<'_>>) -> Done;
        fn locate_chains_each(&self, roots: &[ObjectId], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, unpacked: &mut Vec<ObjectId>) -> Done;
        fn read_groups(&self, reads: &[GroupRead], out: &mut Vec<GroupReadAnswer>) -> Done;
        fn read_groups_classified(&self, reads: &[GroupRead], out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>) -> Done;
        fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Done;
        fn read_pack_selection(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<PersistedPackRead, PersistenceError>;
        fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<AcquiredPackRead, PersistenceError>;
        fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Done;
        fn inode_values_pair(&self, ordinals: [&[u32]; 2], out: &mut [Vec<InodeValueRow>; 2]) -> Result<bool, PersistenceError>;
        fn signatures(&self, out: &mut Vec<SignatureRow>) -> Done;
        fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
        fn whole_pack_bytes(&self) -> usize;
        fn batched_chain_reads(&self) -> bool;
        fn captured_locator_generation(&self) -> Option<u64>;
        fn publication_bytes(&self) -> u64;
        fn publication_pack_cost(&self, pack: &PublishedPack) -> Result<(usize, u64), PersistenceError>;
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.send(|| self.inner.publish(batch))
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.send(|| self.inner.publish_captured_tail(batch))
    }
}

/// 700 bytes unlike any other family's, its versions one byte apart.
fn version(family: usize, version: u8) -> FinalizedObject {
    let mut state = (family as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut raw = [0; 700];
    for byte in &mut raw {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state >> 24) as u8;
    }
    raw[350] ^= version;
    let canonical = encode_whole_file_payload(&raw).unwrap();
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}

fn save(storage: &Storage, files: &[FinalizedObject], import: bool) -> Result<(), StorageError> {
    let save = storage.begin_save()?;
    let save = match import {
        true => save.for_import(),
        false => save,
    };
    for file in files {
        save.accept(file.clone())?;
    }
    save.finish().map(|_| ())
}

/// The second half of the first wave waits for its bases, so the second
/// publication carries it and a whole wave more: over 4,096 objects, which is
/// what one read answers. The other writer has stored them all by then. The
/// import takes the stored ones and reads back; answers the most it lost at once.
pub fn an_import_loses_a_large_publication(mine: Provider, other: Provider) -> usize {
    let half = policy::IMPORT_BATCH_OBJECTS / 2;
    let mut files: Vec<_> = (0..half).map(|family| version(family, 1)).collect();
    files.extend((0..half).map(|family| version(family, 2)));
    files.extend((half..3 * half + 1).map(|family| version(family, 1)));
    let (most, _) = import_beside(mine, other, &files, files.clone(), 1);
    assert!(most > policy::READ_OBJECT_LIMIT, "fixture: {most}");
    most
}

fn beside(mine: Provider, other: Provider, same: Vec<FinalizedObject>, at: usize) -> Arc<Beside> {
    Arc::new(Beside {
        inner: mine,
        at,
        rival: Box::new(move || {
            save(&Storage::new(other.clone()).unwrap(), &same, false).unwrap();
        }),
        lost: Mutex::default(),
        calls: Mutex::default(),
    })
}

/// Another writer stored one object of a whole wave under another role: the
/// import refuses that one, in whichever part of the lost ones it is read.
pub fn an_import_refuses_another_role(mine: Provider, other: Provider, at: usize) {
    let page = |at: usize, role| {
        let bytes = encode_bytes_object(&at.to_be_bytes()).unwrap();
        FinalizedObject::new(role, bytes).unwrap()
    };
    let pages: Vec<_> = (0..policy::IMPORT_BATCH_OBJECTS)
        .map(|at| page(at, ObjectRole::DirectoryLeaf))
        .collect();
    let mut theirs = pages.clone();
    theirs[at] = page(at, ObjectRole::ExtentLeaf);
    let storage = Storage::new(beside(mine, other, theirs, 0)).unwrap();
    let ended = save(&storage, &pages, true);
    assert!(
        matches!(ended, Err(StorageError::Collision(id)) if id == pages[at].id()),
        "{at}: {ended:?}"
    );
}

/// Imports `files` through `mine`, and reads them back. After the first `at`
/// publications another writer stores `same` through `other`: those objects,
/// with the bases it knows. Answers the most one publication lost, and the
/// import's other calls.
pub fn import_beside(
    mine: Provider,
    other: Provider,
    files: &[FinalizedObject],
    same: Vec<FinalizedObject>,
    at: usize,
) -> (usize, BTreeMap<&'static str, usize>) {
    let beside = beside(mine, other, same, at);
    let storage = Storage::new(beside.clone()).unwrap();
    save(&storage, files, true).unwrap();
    let calls = std::mem::take(&mut *beside.calls.lock().unwrap());
    for some in files.chunks(1_000) {
        let ids: Vec<_> = some.iter().map(FinalizedObject::id).collect();
        let read = storage.reader().unwrap().read_objects(&ids).unwrap();
        assert!(some
            .iter()
            .zip(read)
            .all(|(file, read)| read == file.canonical()));
    }
    let lost = beside.lost.lock().unwrap();
    println!("IMPORT_RIVAL lost {lost:?} {calls:?}");
    (lost.iter().copied().max().unwrap(), calls)
}

/// The Store has `bases` earlier versions of each of `families` files, and the other writer
/// stores the one the import brings as a delta on them: what the import lost to
/// stands on them all. An import names no base. Answers as [`import_beside`].
pub fn an_import_loses_to_files_on_bases(
    mine: Provider,
    other: Provider,
    families: usize,
    bases: u8,
) -> (usize, BTreeMap<&'static str, usize>) {
    let of = |version: u8| -> Vec<_> {
        let file = |family| {
            let file = self::version(family, version);
            match version.checked_sub(1) {
                Some(last) => {
                    let base = self::version(family, last).id();
                    file.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap())
                }
                None => file,
            }
        };
        (0..families).map(file).collect()
    };
    let storage = Storage::new(other.clone()).unwrap();
    for version in 0..bases {
        save(&storage, &of(version), false).unwrap();
    }
    let files: Vec<_> = (0..families).map(|family| version(family, bases)).collect();
    import_beside(mine, other, &files, of(bases), 0)
}
