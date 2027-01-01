//! The readers of one Store tell each other where whole files lie: a file one
//! of them located for its length is read by another without a second locate.
//! Whatever the table forgets, overwrites or never held costs a locate, and
//! no reader is answered other bytes.
use crate::{chains, locator_pressure::support, metadata::MemoryMetadata};
use chains::{copy, depth, history, ChainProvider, Shape};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    location::{LocatedChain, ObjectLocation},
    read::SharedPlaces,
    KeptReads, Storage, StorageError, StorageResult,
};
use std::{collections::BTreeSet, sync::Arc};

/// `count` whole files of `length` bytes no compression shortens, saved.
fn files(count: usize, length: usize) -> (Arc<MemoryMetadata>, Vec<FinalizedObject>) {
    let memory = Arc::new(MemoryMetadata::default());
    let writer = Storage::new(memory.clone()).unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let files: Vec<_> = (0..count)
        .map(|_| {
            let bytes: Vec<u8> = (0..length)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let canonical = support::assembled_small_object(&bytes);
            FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
        })
        .collect();
    let save = writer.begin_save().unwrap();
    for file in &files {
        save.accept(file.clone()).unwrap();
    }
    save.finish().unwrap();
    (memory, files)
}
fn ids(files: &[FinalizedObject]) -> Vec<ObjectId> {
    files.iter().map(FinalizedObject::id).collect()
}
/// One of a Store's readers, as a mount opens it.
struct OneReader(Arc<ChainProvider>, Storage, KeptReads);
impl OneReader {
    fn new(
        memory: &Arc<MemoryMetadata>,
        generation: u64,
        places: Option<&Arc<SharedPlaces>>,
    ) -> Self {
        let mut provider = ChainProvider::new(memory.clone());
        provider.batched = true;
        provider.generation = (generation != 0).then_some(generation);
        let provider = Arc::new(provider);
        let mut storage = Storage::new(provider.clone()).unwrap();
        storage.set_strict_hints(true);
        if let Some(places) = places {
            storage = storage.sharing_places(places.clone());
        }
        Self(provider, storage, KeptReads::new())
    }
    fn list(&mut self, ids: &[ObjectId]) {
        self.1.lengths_kept(&mut self.2, ids).unwrap();
    }
    fn read(&mut self, file: &FinalizedObject) {
        let read = self.1.read_kept(&mut self.2, &[file.id()], usize::MAX);
        assert_eq!(read.unwrap()[0], file.canonical());
    }
    /// The objects its locates have asked the provider for.
    fn asked(&self) -> usize {
        self.0.asked.lock().unwrap().iter().map(Vec::len).sum()
    }
}

#[test]
fn a_file_one_reader_listed_is_read_by_another_without_a_locate() {
    let (memory, files) = files(200, 4_000);
    let packs: BTreeSet<_> = {
        let state = memory.state.lock().unwrap();
        files
            .iter()
            .map(|file| state.objects[&file.id()].pack_id)
            .collect()
    };
    assert!(packs.len() > 2, "{} packs", packs.len());
    let places = Arc::default();
    let mut lists = OneReader::new(&memory, 1, Some(&places));
    let mut reads = OneReader::new(&memory, 1, Some(&places));
    lists.list(&ids(&files));
    assert_eq!(lists.asked(), files.len());
    for file in &files {
        reads.read(file);
    }
    // The first file of each pack brings the pack's directory.
    assert_eq!(reads.asked(), packs.len());
    // What the second reader located is told as well.
    for file in &files {
        lists.read(file);
    }
    assert_eq!(lists.asked(), files.len(), "it holds its own locators");
}

#[test]
fn a_place_is_told_only_within_one_generation_and_one_table() {
    let (memory, files) = files(40, 4_000);
    let places = Arc::default();
    for (listed, read, told) in [
        (1, 2, Some(&places)),
        (3, 0, Some(&places)),
        (0, 0, Some(&places)),
        (4, 4, None),
    ] {
        let mut lists = OneReader::new(&memory, listed, Some(&places));
        let mut reads = OneReader::new(&memory, read, told);
        lists.list(&ids(&files));
        for file in &files {
            reads.read(file);
        }
        assert_eq!(
            reads.asked(),
            files.len(),
            "generations {listed} and {read}"
        );
    }
}

#[test]
fn a_file_stored_as_a_delta_is_told_with_its_chain() {
    let shape = Shape {
        files: 12,
        versions: 4,
        size: 6_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, newest, _) = history(shape, |memory| memory);
    let mut depths = Vec::new();
    {
        let state = memory.state.lock().unwrap();
        for id in &newest {
            let bases = std::iter::successors(state.objects[id].base, |id| state.objects[id].base);
            depths.push(bases.count());
        }
    }
    assert!(depths.iter().any(|depth| *depth > 1), "{depths:?}");
    let places = Arc::default();
    let mut lists = OneReader::new(&memory, 1, Some(&places));
    let mut reads = OneReader::new(&memory, 1, Some(&places));
    lists.list(&newest);
    let plain = Storage::new(copy(&memory)).unwrap();
    for id in &newest {
        let expected = plain.reader().unwrap().read_objects(&[*id]).unwrap();
        let read = reads.1.read_kept(&mut reads.2, &[*id], usize::MAX);
        assert_eq!(read.unwrap(), expected);
    }
    // The first file brings the directories of the packs all chains lie in.
    // Each other file's chain is read at once, by one call at most.
    assert_eq!(reads.asked(), 1);
    let calls = reads.0.requests.lock().unwrap().len();
    assert!(calls <= newest.len(), "{calls} group reads");
    assert_eq!(reads.1.diagnostics().chain_hint_stale, 0);
}

/// A row says something wrong until it is put right: the demands that met it
/// fail, and the next ones find what the Store says then, whichever reader is
/// asked.
#[test]
fn a_row_put_right_is_found_after_the_demands_it_failed() {
    type Demand = fn(&mut OneReader, &FinalizedObject) -> StorageResult<bool>;
    let demands: [Demand; 3] = [
        |reader, file| {
            let read = (reader.1).read_kept(&mut reader.2, &[file.id()], usize::MAX)?;
            Ok(read[0] == file.canonical())
        },
        |reader, file| {
            let mut read = reader.1.read_each_kept(&mut reader.2, &[file.id()])?;
            Ok(read.remove(0)? == file.canonical())
        },
        |reader, file| Ok(reader.1.lengths_kept(&mut reader.2, &[file.id()])? == [4_000]),
    ];
    let (memory, files) = files(40, 4_000);
    let row = |file: &FinalizedObject| memory.state.lock().unwrap().objects[&file.id()];
    let put = |row| {
        let mut state = memory.state.lock().unwrap();
        *state.objects.get_mut(&files[5].id()).unwrap() = row;
    };
    let (file, right) = (&files[5], row(&files[5]));
    let beside = (files.iter())
        .find(|other| row(other).pack_id == right.pack_id && other.id() != file.id())
        .unwrap();
    for (nth, demand) in demands.iter().enumerate() {
        let mut wrong = right;
        if nth == 2 {
            wrong.role = ObjectRole::Chunk;
        } else {
            let place = row(beside);
            (wrong.group_number, wrong.record_number) = (place.group_number, place.record_number);
        }
        let places = Arc::default();
        let mut readers = [(); 3].map(|()| OneReader::new(&memory, 1, Some(&places)));
        // The last two have the pack's directory, so a told place is enough.
        readers[1].read(beside);
        readers[2].read(beside);
        put(wrong);
        for reader in &mut readers[..2] {
            demand(reader, file).unwrap_err();
        }
        put(right);
        for reader in &mut readers {
            assert!(demand(reader, file).unwrap(), "demand {nth}");
        }
    }
}

/// An answer that is refused tells no reader anything: its chains are checked
/// before its rows are told.
#[test]
fn a_refused_answer_tells_no_places() {
    let shape = Shape {
        files: 6,
        versions: 3,
        size: 3_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, newest, _) = history(shape, |memory| memory);
    let places = Arc::default();
    let first = OneReader::new(&memory, 1, Some(&places));
    *first.0.edit.lock().unwrap() = Some(Box::new(|answer| {
        answer.chains[0].members[0].canonical_length = 0;
    }));
    // A reader that takes nothing back when it fails.
    let refused = first.1.reader().unwrap().canonical_lengths(&newest);
    let Err(StorageError::Integrity("port chain locator")) = refused else {
        panic!("{refused:?}");
    };
    let mut second = OneReader::new(&memory, 1, Some(&places));
    for id in &newest {
        let read = second.1.read_kept(&mut second.2, &[*id], usize::MAX);
        assert_eq!(ObjectId::for_bytes(&read.unwrap()[0]), *id);
    }
    assert_eq!(second.asked(), newest.len(), "each is asked of the Store");
}

/// A demand for lengths alone that fails forgets as every other does: the
/// next one, this reader's or another's, has them all from the Store.
#[test]
fn lengths_after_a_demand_that_failed_are_the_store_s() {
    let (memory, files) = files(9, 4_000);
    let ids = ids(&files);
    let places = Arc::default();
    let readers = [(); 2].map(|()| OneReader::new(&memory, 1, Some(&places)));
    let lengths = |reader: &OneReader| reader.1.canonical_lengths(&ids);
    let right = lengths(&OneReader::new(&memory, 1, None)).unwrap();
    let put = |by: isize| {
        let mut state = memory.state.lock().unwrap();
        let row = state.objects.get_mut(&ids[3]).unwrap();
        row.canonical_length = row.canonical_length.checked_add_signed(by).unwrap();
    };
    put(1);
    readers[0].1.canonical_lengths(&ids[..8]).unwrap();
    put(-1);
    // The ninth is asked for, and its answer refused.
    *readers[0].0.edit.lock().unwrap() = Some(Box::new(|answer| {
        let (root, members) = (ObjectId::for_bytes(b"unasked"), Vec::new());
        answer.chains.push(LocatedChain { root, members });
    }));
    assert!(matches!(
        lengths(&readers[0]),
        Err(StorageError::Integrity(_))
    ));
    *readers[0].0.edit.lock().unwrap() = None;
    for reader in &readers {
        assert_eq!(lengths(reader).unwrap(), right);
    }
}

/// The file's row was right and its base's was not: that one is asked for
/// again too, though no demand names it.
#[test]
fn a_base_s_row_put_right_is_found_after_the_read_it_failed() {
    let shape = Shape {
        files: 1,
        versions: 2,
        size: 6_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, newest, _) = history(shape, |memory| memory);
    let mut provider = ChainProvider::new(memory.clone());
    provider.batched = true;
    provider.chains = false;
    let storage = Storage::new(Arc::new(provider)).unwrap();
    let mut kept = KeptReads::new();
    let mut read = || storage.read_kept(&mut kept, &newest, usize::MAX);
    let shift = |by: isize| {
        let mut state = memory.state.lock().unwrap();
        let base = state.objects[&newest[0]].base.expect("a delta");
        let row = state.objects.get_mut(&base).unwrap();
        row.record_number = row.record_number.checked_add_signed(by).unwrap();
    };
    shift(1);
    assert!(matches!(read(), Err(StorageError::Integrity(_))));
    shift(-1);
    read().unwrap();
}

/// A base's row said something wrong when its file was told, and was put right
/// since. The one reader that goes by what was told finds that out and takes it
/// back, that of the bases too. The readers after it find the file as one that
/// shares nothing does, and the other files by what was told of them.
#[test]
fn a_base_s_row_put_right_costs_one_reader_and_no_other() {
    let shape = Shape {
        files: 4,
        versions: 5,
        size: 40_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, newest, _) = history(shape, |memory| memory);
    let (file, others) = (newest[1], [newest[0], newest[2], newest[3]]);
    let read = |reader: &mut OneReader, id| {
        let read = reader.1.read_kept(&mut reader.2, &[id], usize::MAX)?;
        assert_eq!(ObjectId::for_bytes(&read[0]), id);
        Ok::<_, StorageError>(())
    };
    // What the read of `file` costs a reader that has read the others.
    let costs = |reader: &mut OneReader| {
        others.iter().for_each(|id| read(reader, *id).unwrap());
        let before = reader.1.diagnostics();
        read(reader, file).unwrap();
        let after = reader.1.diagnostics();
        assert_eq!(after.chain_hint_stale, 0);
        [
            after.locate - before.locate,
            after.group_reads - before.group_reads,
        ]
    };
    let alone = costs(&mut OneReader::new(&memory, 1, None));
    assert_eq!(alone, [1, 1], "a locate, and its groups in one call");
    type Wrong = fn(&mut ObjectLocation);
    let wrongs: [(&str, Wrong); 3] = [
        ("another record", |row| row.record_number += 1),
        ("no such group", |row| row.group_number += 40),
        ("another length", |row| row.canonical_length += 1),
    ];
    let bases = depth(&memory, file);
    assert!(bases > 1, "fixture");
    for ((name, wrong), level) in wrongs.iter().flat_map(|w| (1..=bases).map(move |l| (w, l))) {
        for failed in [false, true] {
            let places = Arc::default();
            let mut readers = [(); 5].map(|()| OneReader::new(&memory, 1, Some(&places)));
            let base = {
                let state = memory.state.lock().unwrap();
                (0..level).fold(file, |id, _| state.objects[&id].base.unwrap())
            };
            let right = memory.state.lock().unwrap().objects[&base];
            let put = |row| memory.state.lock().unwrap().objects.insert(base, row);
            let mut row = right;
            wrong(&mut row);
            put(row);
            let [first, second, later @ ..] = &mut readers;
            first.list(&newest);
            // Not strict: a demand goes on from the Store's rows.
            first.1.set_strict_hints(false);
            second.1.set_strict_hints(false);
            if failed {
                read(first, file).unwrap_err();
            }
            put(right);
            let case = format!("{name}, base {level}, a demand failed: {failed}");
            if !failed {
                others.iter().for_each(|id| read(second, *id).unwrap());
                read(second, file).unwrap();
                assert_eq!(second.1.diagnostics().chain_hint_stale, 1, "{case}");
            }
            // The next reader tells the file anew.
            assert_eq!(costs(&mut later[0]), alone, "{case}");
            assert_eq!(later[0].0.asked.lock().unwrap().len(), 2, "{case}");
            assert_eq!(costs(&mut later[1]), [0, 1], "{case}");
            read(&mut later[2], file).unwrap();
        }
    }
}

/// Four readers list and read half as many files again as the table has
/// places, all at once: places are overwritten while others read them.
#[test]
fn readers_that_overwrite_each_others_places_read_the_right_files() {
    const FILES: usize = 24 * 1024;
    let (memory, files) = files(FILES, 24);
    let places = Arc::default();
    let asked: usize = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|nth| {
                let (memory, files, places) = (&memory, &files, &places);
                scope.spawn(move || {
                    let mut reader = OneReader::new(memory, 1, Some(places));
                    // Each starts elsewhere: it reads what another listed.
                    let order: Vec<_> = (0..FILES)
                        .map(|at| (at + nth * FILES / 4) % FILES)
                        .collect();
                    for window in order.chunks(512) {
                        let listed: Vec<_> = window.iter().map(|at| files[*at].id()).collect();
                        reader.list(&listed);
                        for at in window.iter().step_by(7) {
                            reader.read(&files[(*at + FILES / 4) % FILES]);
                        }
                    }
                    reader.asked()
                })
            })
            .collect();
        let asked = readers.into_iter().map(|reader| reader.join().unwrap());
        asked.sum()
    });
    let alone = 4 * (FILES + FILES.div_ceil(7));
    assert!(asked < alone, "{asked} of {alone} located");
}
