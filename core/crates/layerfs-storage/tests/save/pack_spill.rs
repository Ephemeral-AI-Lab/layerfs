//! #414: the own packs a Save drops from memory go to its spill, and a
//! later ring proposal of one reads it there, not from the Store. The spill
//! changes no stored byte. A Save decides once whether it spills; one that
//! does not, or a spill past its bound, reads the Store as before. Every
//! refused spill call, and a record that is missing or does not
//! authenticate, fails the Save; and the spill goes with the Save however
//! it ends.
use crate::{metadata, support};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    port::{PackSpill, PackSpills, PersistenceError},
    save::{IndexProfile, WriteOutcome},
    Storage, StorageError,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

/// Families of incompressible whole files: their first versions together
/// pass the 16 MiB a Save keeps in memory, so the earliest leave it before
/// their second versions propose them.
const FAMILIES: usize = 400;
const FILE_BYTES: usize = 48 * 1024;

fn random(seed: u64, len: usize) -> Vec<u8> {
    let mut state =
        0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_add(1).wrapping_mul(0x2545_f491_4f6c_dd1d);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn file(family: usize, version: u8) -> FinalizedObject {
    let mut raw = random(family as u64, FILE_BYTES);
    raw[family] ^= version;
    raw[FILE_BYTES - 50] ^= version;
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

fn objects() -> Vec<FinalizedObject> {
    let mut objects: Vec<_> = (0..FAMILIES).map(|family| file(family, 1)).collect();
    objects.extend((0..FAMILIES).map(|family| file(family, 2)));
    objects
}

/// A spill in memory: records by pack id, shared with the test.
#[derive(Default)]
struct Records {
    packs: HashMap<i64, Vec<u8>>,
    puts: u64,
    gets: u64,
    open: usize,
}
#[derive(Clone, Default)]
struct MemorySpills {
    records: Arc<Mutex<Records>>,
    limit: Option<usize>,
    /// `open` decides this Save does not spill.
    off: bool,
    refuse_open: bool,
    refuse_puts: bool,
    refuse_gets: bool,
    /// Process bytes left: `put` answers `false` past them.
    budget: Option<usize>,
    lose: bool,
    corrupt: bool,
}
fn refused() -> PersistenceError {
    PersistenceError::Refused {
        status: "Capacity: test".to_owned(),
    }
}
struct MemorySpill(MemorySpills);
impl PackSpills for MemorySpills {
    fn open(&self) -> Result<Option<Box<dyn PackSpill>>, PersistenceError> {
        if self.refuse_open {
            return Err(refused());
        }
        if self.off {
            return Ok(None);
        }
        let mut records = self.records.lock().unwrap();
        records.open += 1;
        records.packs.clear();
        Ok(Some(Box::new(MemorySpill(self.clone()))))
    }
    fn limit(&self) -> usize {
        self.limit
            .unwrap_or(layerfs_storage::policy::SAVE_SPILL_BYTES)
    }
}
impl PackSpill for MemorySpill {
    fn put(&mut self, pack_id: i64, body: &[u8]) -> Result<bool, PersistenceError> {
        if self.0.refuse_puts {
            return Err(refused());
        }
        let mut records = self.0.records.lock().unwrap();
        let held: usize = records.packs.values().map(Vec::len).sum();
        if self
            .0
            .budget
            .is_some_and(|budget| held + body.len() > budget)
        {
            return Ok(false);
        }
        records.puts += 1;
        records.packs.insert(pack_id, body.to_vec());
        Ok(true)
    }
    fn get(&mut self, pack_id: i64) -> Result<Option<Vec<u8>>, PersistenceError> {
        if self.0.refuse_gets {
            return Err(refused());
        }
        let mut records = self.0.records.lock().unwrap();
        records.gets += 1;
        let mut body = records
            .packs
            .get(&pack_id)
            .cloned()
            .filter(|_| !self.0.lose);
        if let Some(body) = body.as_mut().filter(|_| self.0.corrupt) {
            let last = body.len() - 1;
            body[last] ^= 1;
        }
        Ok(body)
    }
}
impl Drop for MemorySpill {
    fn drop(&mut self) {
        let mut records = self.0.records.lock().unwrap();
        records.open -= 1;
        records.packs.clear();
    }
}

fn last_save(storage: &Storage) -> IndexProfile {
    let history = storage.save_work();
    history.recent[((history.completed - 1) % 4) as usize]
        .selection
        .index
}

fn run(storage: &Storage, objects: &[FinalizedObject]) -> Result<WriteOutcome, StorageError> {
    let save = storage.begin_save()?;
    for object in objects {
        save.accept(object.clone())?;
    }
    save.finish()
}

/// Stores `objects` on a new memory Store, with `spills` when given.
fn stored(
    spills: Option<&MemorySpills>,
    objects: &[FinalizedObject],
) -> (
    Arc<metadata::MemoryMetadata>,
    Result<WriteOutcome, StorageError>,
    Option<IndexProfile>,
) {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let mut storage = Storage::new(metadata.clone()).unwrap();
    if let Some(spills) = spills {
        storage = storage.spilling_packs(Arc::new(spills.clone()));
    }
    let outcome = run(&storage, objects);
    let index = outcome.is_ok().then(|| last_save(&storage));
    (metadata, outcome, index)
}

fn read_back(metadata: Arc<metadata::MemoryMetadata>, objects: &[FinalizedObject]) {
    let reader = Storage::new(metadata).unwrap();
    let reader = reader.reader().unwrap();
    for objects in objects.chunks(256) {
        let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
        for (bytes, object) in reader.read_objects(&ids).unwrap().iter().zip(objects) {
            assert_eq!(bytes.as_slice(), object.canonical());
        }
    }
}

fn locations(
    metadata: &metadata::MemoryMetadata,
) -> BTreeMap<ObjectId, layerfs_storage::location::ObjectLocation> {
    metadata.state.lock().unwrap().objects.clone()
}

fn same(left: &WriteOutcome, right: &WriteOutcome) {
    let key = |o: &WriteOutcome| {
        (
            o.inserted,
            o.full_records,
            o.prefix_records,
            o.packs,
            o.canonical_bytes,
            o.stored_bytes,
            o.metadata_bytes,
        )
    };
    assert_eq!(key(left), key(right));
}

#[test]
fn a_save_reads_its_dropped_ring_bases_from_its_spill() {
    let objects = objects();
    let (plain, without, before) = stored(None, &objects);
    let before = before.unwrap();
    // Without a spill the dropped bases are read from the Store.
    assert!(before.own.own_reads[2] > 0, "{before:#?}");
    let spills = MemorySpills::default();
    let (metadata, with, index) = stored(Some(&spills), &objects);
    let index = index.unwrap();
    assert!(index.own.spilled > 0, "{index:#?}");
    assert!(index.own.spill_hits > 0, "{index:#?}");
    // Without a spill, packs published 64 or more packs earlier are read
    // back, many of them again and again. With it, the Store reads left
    // are of recent packs only: every older base came from the spill.
    assert!(
        before.own.read_ages[1..].iter().sum::<u64>() > 0,
        "{before:#?}"
    );
    assert_eq!(index.own.read_ages[1..], [0; 5], "{index:#?}");
    assert!(
        index.own.own_reads[2] < before.own.own_reads[2],
        "{before:#?} {index:#?}"
    );
    assert_eq!((index.own.spill_off, index.own.spill_over), (0, 0));
    // Each pack is written once.
    let records = spills.records.lock().unwrap();
    assert_eq!(records.puts, index.own.spilled);
    assert_eq!(records.open, 0, "the spill goes with the Save");
    drop(records);
    // Nothing stored differs.
    same(&without.unwrap(), &with.unwrap());
    assert_eq!(locations(&plain), locations(&metadata));
    read_back(metadata, &objects);
}

#[test]
fn past_a_bound_the_spill_takes_no_more_packs_and_serves_those_it_has() {
    let objects = objects();
    let (_, without, before) = stored(None, &objects);
    let (without, before) = (without.unwrap(), before.unwrap());
    let limited = MemorySpills {
        limit: Some(1024 * 1024),
        ..MemorySpills::default()
    };
    let budgeted = MemorySpills {
        budget: Some(1024 * 1024),
        ..MemorySpills::default()
    };
    for spills in [limited, budgeted] {
        let (metadata, with, index) = stored(Some(&spills), &objects);
        let index = index.unwrap();
        // One bound reached, no error: the packs spilled before it serve,
        // the later ones are read from the Store.
        assert_eq!((index.own.spill_over, index.own.spill_off), (1, 0));
        assert!(
            index.own.spilled > 0 && index.own.spill_hits > 0,
            "{index:#?}"
        );
        assert!(index.own.spill_peak_bytes <= 1024 * 1024, "{index:#?}");
        assert!(index.own.own_reads[2] > 0, "{index:#?}");
        assert!(
            index.own.own_reads[2] < before.own.own_reads[2],
            "{index:#?}"
        );
        assert_eq!(spills.records.lock().unwrap().open, 0);
        same(&without, &with.unwrap());
        read_back(metadata, &objects);
    }
}

#[test]
fn a_save_that_decides_not_to_spill_reads_the_store_as_before() {
    let objects = objects();
    let (_, without, before) = stored(None, &objects);
    let before = before.unwrap();
    let spills = MemorySpills {
        off: true,
        ..MemorySpills::default()
    };
    let (metadata, with, index) = stored(Some(&spills), &objects);
    let index = index.unwrap();
    assert_eq!(
        (index.own.spill_off, index.own.spilled),
        (1, 0),
        "{index:#?}"
    );
    assert_eq!(index.own.own_reads, before.own.own_reads);
    same(&without.unwrap(), &with.unwrap());
    read_back(metadata, &objects);
}

#[test]
fn a_refused_spill_call_or_a_bad_record_fails_the_save() {
    let objects = objects();
    let cases = [
        MemorySpills {
            refuse_open: true,
            ..MemorySpills::default()
        },
        MemorySpills {
            refuse_puts: true,
            ..MemorySpills::default()
        },
        MemorySpills {
            refuse_gets: true,
            ..MemorySpills::default()
        },
        MemorySpills {
            lose: true,
            ..MemorySpills::default()
        },
        MemorySpills {
            corrupt: true,
            ..MemorySpills::default()
        },
    ];
    for (case, spills) in cases.into_iter().enumerate() {
        let (_, outcome, _) = stored(Some(&spills), &objects);
        match case {
            0..=2 => assert!(
                matches!(&outcome, Err(error) if !matches!(error, StorageError::Integrity(_))),
                "case {case}: {outcome:?}"
            ),
            _ => assert!(
                matches!(outcome, Err(StorageError::Integrity("spilled pack"))),
                "case {case}: {outcome:?}"
            ),
        }
        assert_eq!(spills.records.lock().unwrap().open, 0, "case {case}");
    }
}

#[test]
fn an_abandoned_save_leaves_no_spill() {
    let spills = MemorySpills::default();
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata)
        .unwrap()
        .spilling_packs(Arc::new(spills.clone()));
    {
        let save = storage.begin_save().unwrap();
        // More than memory keeps, even with the last wave unpublished.
        for family in 0..FAMILIES + 200 {
            save.accept(file(family, 1)).unwrap();
        }
        assert_eq!(spills.records.lock().unwrap().open, 1, "spilled while open");
    }
    let records = spills.records.lock().unwrap();
    assert_eq!((records.open, records.packs.len()), (0, 0));
    drop(records);
    // The next Save starts with nothing spilled.
    run(&storage, &[file(0, 3)]).unwrap();
    let index = last_save(&storage);
    assert_eq!(index.own.spill_hits, 0, "{index:#?}");
}
