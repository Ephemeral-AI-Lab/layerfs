//! #414: a Save's ring proposals name FULL files it stored earlier; it
//! answers their locators from its ring locators and their packs from the
//! packs it published, so it sends no locate and reads no pack of its own
//! back, even after more of its own rows than its window and the locator
//! cache hold. A Save on another handle over a provider with batched reads
//! locates the ring entries earlier Saves admitted once, together, after as
//! many lone proposal locates as the fill has pages; over one without, it
//! fills nothing. The objects read back byte for byte.
//!
//! What the Save keeps for itself never answers for anyone else: a file it
//! lost is located again, an abandoned Save or a dropped prepared tail
//! leaves nothing behind, and a joined read names its kept packs resident.
use crate::{chains, metadata, support};
use layerfs_content::{
    file::mapping::encode_chunk_object, object::codec::encode_bytes_object, FinalizedConsumer,
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{location::PackDomain, policy, save::IndexProfile, Storage, StorageError};
use std::{collections::BTreeSet, sync::Arc};

const FAMILIES: usize = 40;

/// A whole file of `family`, `version` bytes apart from the family's others
/// and unlike every other family, with no declared base: the ring proposes
/// one.
fn file(family: usize, version: u8) -> FinalizedObject {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ ((family as u64 + 1) << 17);
    let mut raw: Vec<u8> = (0..6_000 + family * 101)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    raw[family * 7] ^= version;
    raw[5_950] ^= version;
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

fn chunk(n: usize) -> FinalizedObject {
    let mut bytes = support::noise(64);
    bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&bytes).unwrap()).unwrap()
}

/// The last completed Save's own counts.
fn last_save(storage: &Storage) -> IndexProfile {
    let history = storage.save_work();
    history.recent[((history.completed - 1) % 4) as usize]
        .selection
        .index
}

fn save(storage: &Storage, objects: &[FinalizedObject]) {
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
}

fn read_back(metadata: Arc<metadata::MemoryMetadata>, objects: &[FinalizedObject]) {
    let reader = Storage::new(metadata).unwrap();
    let reader = reader.reader().unwrap();
    for objects in objects.chunks(512) {
        let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
        for (bytes, object) in reader.read_objects(&ids).unwrap().iter().zip(objects) {
            assert_eq!(bytes.as_slice(), object.canonical());
        }
    }
}

#[test]
fn a_save_reads_none_of_its_own_ring_bases_back() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    // The bases, then more of the Save's own rows than its window and the
    // locator cache hold, then a new version of each base.
    let mut objects: Vec<_> = (0..FAMILIES).map(|family| file(family, 1)).collect();
    objects.extend((0..policy::SAVE_PUBLISHED_LOCATORS + 2_048).map(chunk));
    objects.extend((0..FAMILIES).map(|family| file(family, 2)));
    save(&storage, &objects);
    let index = last_save(&storage);
    assert_eq!(index.locates.proposal.statements, 0, "{index:#?}");
    assert!(index.ring_hits > 0, "{index:#?}");
    assert_eq!(index.own.own_reads, [0; 4], "{index:#?}");
    assert!(index.own.hits > 0, "{index:#?}");
    assert!(index.own.peak_bytes <= policy::SAVE_OWN_PACK_BYTES as u64);
    read_back(metadata, &objects);
}

#[test]
fn a_save_locates_the_ring_of_earlier_saves_once() {
    for batched in [true, false] {
        let metadata = Arc::new(metadata::MemoryMetadata::default());
        let first: Vec<_> = (0..FAMILIES).map(|family| file(family, 1)).collect();
        save(&Storage::new(metadata.clone()).unwrap(), &first);
        // Another handle: nothing of the first Save is cached.
        let mut provider = chains::ChainProvider::new(metadata.clone());
        provider.chains = false;
        provider.batched = batched;
        let storage = Storage::new(Arc::new(provider)).unwrap();
        let second: Vec<_> = (0..FAMILIES).map(|family| file(family, 2)).collect();
        save(&storage, &second);
        let index = last_save(&storage);
        if batched {
            // One page of earlier entries: the first proposal is located
            // alone, the second fills the ring, the rest send nothing.
            assert_eq!(index.locates.ring.statements, 1, "{index:#?}");
            assert_eq!(index.ring_filled, FAMILIES as u64, "{index:#?}");
            assert_eq!(index.locates.proposal.statements, 1, "{index:#?}");
            assert!(index.ring_hits > 0, "{index:#?}");
        } else {
            assert_eq!(index.locates.ring.statements, 0, "{index:#?}");
            assert_eq!(index.ring_filled, 0, "{index:#?}");
        }
        let mut all = first;
        all.extend(second);
        read_back(metadata, &all);
    }
}

#[test]
fn a_save_with_one_ring_proposal_sends_one_locate() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let first: Vec<_> = (0..FAMILIES).map(|family| file(family, 1)).collect();
    save(&Storage::new(metadata.clone()).unwrap(), &first);
    let storage = Storage::new(batched(&metadata)).unwrap();
    save(&storage, &[file(0, 2)]);
    let index = last_save(&storage);
    // As main: one locate of one id (selection's, for the one proposal),
    // no fill of the earlier entries.
    let sites = index.locates;
    let alone = sites.proposal.statements + sites.selection.statements;
    assert_eq!(alone, 1, "{index:#?}");
    assert_eq!(index.locates.ring.statements, 0, "{index:#?}");
    assert_eq!(index.ring_filled, 0, "{index:#?}");
}

/// A whole file of 6,000 incompressible bytes for any number of families,
/// `version` bytes apart from the family's others.
fn small_file(family: usize, version: u8) -> FinalizedObject {
    let mut raw = random((1 << 40) + family as u64, 6_000);
    raw[100] ^= version;
    raw[5_950] ^= version;
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

#[test]
fn a_fill_of_more_than_one_page_waits_as_many_proposals() {
    // Past one fill page of earlier entries: two pages.
    let families = 2_100;
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let first: Vec<_> = (0..families).map(|family| small_file(family, 1)).collect();
    save(&Storage::new(metadata.clone()).unwrap(), &first);
    let storage = Storage::new(batched(&metadata)).unwrap();
    let second: Vec<_> = (0..8).map(|family| small_file(family, 2)).collect();
    save(&storage, &second);
    let index = last_save(&storage);
    // Two proposals located alone, then the fill in two statements, and
    // the ring answers the rest.
    let sites = index.locates;
    assert_eq!(sites.proposal.statements, 2, "{index:#?}");
    assert_eq!(sites.ring.statements, 2, "{index:#?}");
    assert_eq!(index.ring_filled, families as u64, "{index:#?}");
    assert!(index.ring_hits > 0, "{index:#?}");
    let mut all = first;
    all.extend(second);
    read_back(metadata, &all);
}

/// Incompressible bytes, different for each `seed`.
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

/// A metadata object of `len` incompressible bytes.
fn state(seed: u64, len: usize) -> FinalizedObject {
    let bytes = random(seed, len);
    FinalizedObject::new(ObjectRole::FileState, encode_bytes_object(&bytes).unwrap()).unwrap()
}

fn batched(metadata: &Arc<metadata::MemoryMetadata>) -> Arc<chains::ChainProvider> {
    let mut provider = chains::ChainProvider::new(metadata.clone());
    provider.chains = false;
    provider.batched = true;
    Arc::new(provider)
}

/// Accepts `objects`, then repeats a filler past one batch so their wave
/// runs. A new version among them waits for its FULL base, so the base is
/// published (as `read/locator_pressure.rs` forces it).
fn one_wave(sink: &mut layerfs_storage::SaveSink<'_, '_>, objects: &[FinalizedObject]) {
    for object in objects {
        sink.accept(object.clone()).unwrap();
    }
    let filler = state(u64::MAX, 16);
    for _ in objects.len()..=policy::BATCH_OBJECT_LIMIT {
        sink.accept(filler.clone()).unwrap();
    }
}

#[test]
fn a_joined_read_during_a_save_names_its_kept_packs_resident() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let mut provider = chains::ChainProvider::new(metadata.clone());
    provider.chains = false;
    provider.batched = true;
    provider.joined = true;
    let provider = Arc::new(provider);
    let storage = Storage::new(provider.clone()).unwrap();
    // The object read, then more metadata than the published bodies keep,
    // then more rows than the window and the locator cache hold: only the
    // kept own packs still hold its pack.
    let read = state(0, 32 * 1024);
    let mut objects = vec![read.clone()];
    objects.extend((1..=96).map(|n| state(n, 32 * 1024)));
    let rows = policy::SAVE_PUBLISHED_LOCATORS + 2 * policy::READ_OBJECT_LIMIT;
    objects.extend((0..rows as u64).map(|n| state(1_000 + n, 16)));
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let pack = metadata.state.lock().unwrap().objects[&read.id()].pack_id;
    let reader = storage.reader_after_save().unwrap();
    // Before the fix the Store sent the kept pack back and the read failed
    // with Integrity("joined locator pack reply").
    assert_eq!(
        reader.read_objects(&[read.id()]).unwrap(),
        [read.canonical()]
    );
    drop(reader);
    let residents = provider.residents.lock().unwrap().clone();
    assert!(
        residents.last().is_some_and(|ids| ids.contains(&pack)),
        "{pack}"
    );
    save.finish().unwrap();
    read_back(metadata, &objects);
}

/// More metadata rows than the shared locator cache holds, published by
/// another handle: reading them all leaves none of a Save's rows cached.
fn elsewhere(metadata: &Arc<metadata::MemoryMetadata>) -> Vec<FinalizedObject> {
    let rows: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 + 512)
        .map(|n| state(2_000_000 + n, 16))
        .collect();
    save(&Storage::new(metadata.clone()).unwrap(), &rows);
    rows
}

/// Reads `objects` back on `storage`'s handle, a page at a time; with
/// `after_save`, as a reader of the open Save.
fn read_on(storage: &Storage, objects: &[FinalizedObject], after_save: bool) {
    let reader = match after_save {
        true => storage.reader_after_save().unwrap(),
        false => storage.reader().unwrap(),
    };
    for objects in objects.chunks(512) {
        let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
        for (bytes, object) in reader.read_objects(&ids).unwrap().iter().zip(objects) {
            assert_eq!(bytes.as_slice(), object.canonical());
        }
    }
}

/// A Save whose first wave loses a file to another writer.
struct Losing {
    /// The Store's rows read to empty the cache.
    rows: Vec<FinalizedObject>,
    provider: Arc<chains::ChainProvider>,
    lost: FinalizedObject,
    /// The packs the other writers left.
    others: Arc<std::sync::Mutex<BTreeSet<i64>>>,
}

/// A Save whose first wave loses `file(0, 1)` to another writer, which
/// publishes it just before; the wave also holds a new version waiting for
/// it as its FULL base.
fn losing_save(metadata: &Arc<metadata::MemoryMetadata>, joined: bool) -> Losing {
    let rows = elsewhere(metadata);
    let lost = file(0, 1);
    let mut provider = chains::ChainProvider::new(metadata.clone());
    provider.chains = false;
    provider.batched = true;
    provider.joined = joined;
    let others = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
    let (other, winner, packs) = (metadata.clone(), lost.clone(), others.clone());
    *provider.before_publish.lock().unwrap() = Some(Box::new(move || {
        save(&Storage::new(other.clone()).unwrap(), &[winner]);
        *packs.lock().unwrap() = other.state.lock().unwrap().packs.keys().copied().collect();
    }));
    Losing {
        rows,
        provider: Arc::new(provider),
        lost,
        others,
    }
}

/// The payload packs the Save published: every one the other writers did not.
fn own_payload(metadata: &metadata::MemoryMetadata, others: &BTreeSet<i64>) -> Vec<i64> {
    let state = metadata.state.lock().unwrap();
    let packs = state
        .packs
        .values()
        .filter(|pack| !others.contains(&pack.info.pack_id));
    packs
        .filter(|pack| pack.info.domain == PackDomain::Payload)
        .map(|pack| pack.info.pack_id)
        .collect()
}

#[test]
fn a_file_the_save_lost_reads_from_the_winner() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let Losing {
        rows,
        provider,
        lost,
        others,
    } = losing_save(&metadata, true);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    one_wave(&mut save.sink(), &[lost.clone(), file(0, 2)]);
    assert!(provider.before_publish.lock().unwrap().is_none());
    let winner = metadata.state.lock().unwrap().objects[&lost.id()].pack_id;
    let own = own_payload(&metadata, &others.lock().unwrap());
    assert!(!own.is_empty() && !own.contains(&winner));
    // Reading the other rows locates them in joined statements and leaves
    // none of the Save's rows cached.
    provider.residents.lock().unwrap().clear();
    read_on(&storage, &rows, true);
    let residents = provider.residents.lock().unwrap().concat();
    assert!(!residents.is_empty());
    // The Save kept no pack for the file it lost: none of its payload
    // packs is resident.
    assert!(
        residents.iter().all(|id| !own.contains(id)),
        "{residents:?} {own:?}"
    );
    // The lost file reads from the winner's pack, never from the Save's.
    provider.sent.lock().unwrap().clear();
    read_on(&storage, &[lost.clone()], true);
    let sent = provider.sent.lock().unwrap().clone();
    assert!(sent.contains(&winner), "{sent:?} {winner}");
    assert!(sent.iter().all(|id| !own.contains(id)), "{sent:?} {own:?}");
    save.finish().unwrap();
    read_back(metadata, &[lost, file(0, 2)]);
}

#[test]
fn a_file_the_save_lost_leaves_no_ring_row() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let Losing {
        rows,
        provider,
        lost,
        ..
    } = losing_save(&metadata, false);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.sink();
    one_wave(&mut sink, &[lost.clone(), file(0, 2)]);
    assert!(provider.before_publish.lock().unwrap().is_none());
    read_on(&storage, &rows, true);
    // A later version proposes the lost file as its base: no ring row
    // answers for it, its winner is located.
    one_wave(&mut sink, &[file(0, 3)]);
    save.finish().unwrap();
    let index = last_save(&storage);
    assert_eq!(index.ring_hits, 0, "{index:#?}");
    read_back(metadata, &[lost, file(0, 2), file(0, 3)]);
}

#[test]
fn an_abandoned_save_leaves_nothing_for_the_next() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let rows = elsewhere(&metadata);
    let provider = batched(&metadata);
    let storage = Storage::new(provider.clone()).unwrap();
    // More rows than the cache holds, so the first ones are answered by the
    // Save's window only.
    let published: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 + 1_024)
        .map(|n| state(3_000_000 + n, 16))
        .collect();
    {
        let save = storage.begin_save().unwrap();
        one_wave(&mut save.sink(), &published);
        assert!(metadata
            .state
            .lock()
            .unwrap()
            .objects
            .contains_key(&published[0].id()));
    }
    // The abandoned Save's window is gone: its rows are located again.
    read_on(&storage, &rows, false);
    let before = provider.calls("locate");
    read_on(&storage, &published[..1], false);
    assert!(provider.calls("locate") > before);
    save(&storage, &[file(0, 3)]);
    let index = last_save(&storage);
    assert_eq!((index.ring_hits, index.own.hits), (0, 0), "{index:#?}");
}

#[test]
fn a_dropped_prepared_tail_leaves_no_location() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    let only = file(3, 1);
    let save = storage.begin_save().unwrap();
    save.accept(only.clone()).unwrap();
    let tail = save.finish_prepared().unwrap();
    let reader = storage.reader_after_save().unwrap();
    assert_eq!(
        reader.read_objects(&[only.id()]).unwrap(),
        [only.canonical()]
    );
    drop(reader);
    drop(tail);
    let missing = storage.reader().unwrap().read_objects(&[only.id()]);
    assert!(
        matches!(missing, Err(StorageError::ObjectMissing(id)) if id == only.id()),
        "{missing:?}"
    );
}

#[test]
fn an_object_published_in_an_earlier_wave_is_not_stored_again() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    let again = file(5, 1);
    let save = storage.begin_save().unwrap();
    let mut sink = save.sink();
    one_wave(&mut sink, &[again.clone(), file(5, 2)]);
    assert!(metadata
        .state
        .lock()
        .unwrap()
        .objects
        .contains_key(&again.id()));
    one_wave(&mut sink, &[again.clone(), state(6, 16)]);
    let outcome = save.finish().unwrap();
    // `again`, its new version, the filler and the second wave's new object.
    assert_eq!(outcome.inserted, 4, "{outcome:?}");
    read_back(metadata, &[again]);
}

/// A whole file of 45,000 incompressible bytes for any number of
/// families, `version` bytes apart from the family's others. A wave of
/// them reaches a publication's canonical bytes (4 MiB less one byte by
/// default) after 93 files, far below its 512 objects: past 8 KiB a file
/// on average does (past 32 KiB on PostgreSQL's 16 MiB).
fn large_file(family: usize, version: u8) -> FinalizedObject {
    let mut raw = random((1 << 41) + family as u64, 45_000);
    raw[100] ^= version;
    raw[44_950] ^= version;
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

#[test]
fn a_wave_split_over_publications_keeps_every_ring_base() {
    // At the default wave size, a wave of large FULL files is cut at a
    // publication's canonical bytes, and the packs its lanes carried from
    // the wave before push its ready packs past them: its publication
    // splits, the ring rows in the last part. The FULL files of the
    // earlier parts are ring entries all the same: a later version
    // proposes each as its base with no locate, and reads none of their
    // packs back from the Store.
    let families = 280;
    let first: Vec<_> = (0..families).map(|family| large_file(family, 1)).collect();
    let second: Vec<_> = (0..families).map(|family| large_file(family, 2)).collect();
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    let mut objects = first.clone();
    objects.extend((0..policy::SAVE_PUBLISHED_LOCATORS + 2_048).map(chunk));
    objects.extend(second.iter().cloned());
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    let index = last_save(&storage);
    {
        use std::hash::{Hash, Hasher};
        let state = metadata.state.lock().unwrap();
        // The case: publications carried first versions whose ring rows a
        // later one carried, and first versions whose pack an earlier one
        // carried.
        let ids: BTreeSet<ObjectId> = first.iter().map(FinalizedObject::id).collect();
        let (mut apart, mut packless) = (0, 0);
        for batch in &state.registrations {
            let rows: BTreeSet<_> = batch.signatures.iter().map(|row| row.object_id).collect();
            let packs: BTreeSet<_> = batch.packs.iter().map(|pack| pack.info().pack_id).collect();
            for row in batch
                .objects
                .iter()
                .filter(|row| ids.contains(&row.object_id))
            {
                apart += usize::from(!rows.contains(&row.object_id));
                packless += usize::from(!packs.contains(&row.pack_id));
            }
        }
        eprintln!("first versions apart from their ring rows {apart}, from their packs {packless}");
        assert!(apart > 0 && packless > 0, "no wave split");
        // What is stored does not depend on it: each second version
        // against its first.
        for (first, second) in first.iter().zip(&second) {
            assert_eq!(state.objects[&second.id()].base, Some(first.id()));
        }
        let mut stored = std::collections::hash_map::DefaultHasher::new();
        for (id, row) in &state.objects {
            (
                id,
                row.pack_id,
                row.group_number,
                row.record_number,
                row.base,
            )
                .hash(&mut stored);
        }
        for (id, pack) in &state.packs {
            (id, pack.body.as_slice()).hash(&mut stored);
        }
        eprintln!(
            "stored {:016x}: {} objects, {} full, {} prefix, {} packs, {} bytes",
            stored.finish(),
            outcome.inserted,
            outcome.full_records,
            outcome.prefix_records,
            outcome.packs,
            outcome.stored_bytes
        );
    }
    assert_eq!(outcome.prefix_records, families as u64, "{outcome:?}");
    // Every pack the Save kept is still in memory.
    assert_eq!(index.own.dropped, 0, "{index:#?}");
    assert_eq!(index.locates.proposal.statements, 0, "{index:#?}");
    assert_eq!(index.own.own_reads, [0; 4], "{index:#?}");
    read_back(metadata, &objects);
}

/// The waves of a Save of `count` objects of `raw` bytes: those the object
/// bound, the byte bound and the finish tail ended.
fn wave_ends(count: usize, raw: usize) -> (u64, u64, u64) {
    let storage = Storage::new(Arc::new(metadata::MemoryMetadata::default())).unwrap();
    let objects: Vec<_> = (0..count).map(|n| state(n as u64, raw)).collect();
    save(&storage, &objects);
    let index = last_save(&storage);
    (
        index.object_bound_waves,
        index.byte_bound_waves,
        index.finish_tail_waves,
    )
}

#[test]
fn a_wave_is_counted_by_the_bound_that_ended_it() {
    let capacities = Storage::new(Arc::new(metadata::MemoryMetadata::default()))
        .unwrap()
        .capacities();
    let (objects, bytes) = (capacities.batch_objects as u64, capacities.batch_bytes);
    // Full by count alone: a bound ends a wave when the next object arrives,
    // so the last objects always stay for the finish tail.
    assert_eq!(wave_ends(0, 16), (0, 0, 0));
    assert_eq!(wave_ends(objects as usize, 16), (0, 0, 1));
    assert_eq!(wave_ends((objects * 2 + 3) as usize, 16), (2, 0, 1));
    // Full by bytes first, so fewer than `objects` a wave: two waves and a
    // tail of one.
    let a_wave = (bytes / state(0, 9_000).canonical_len() as u64) as usize;
    assert!(
        a_wave < objects as usize,
        "the byte bound must end a wave before the object bound: {a_wave} objects of 9,000 bytes"
    );
    assert_eq!(wave_ends(a_wave * 2 + 1, 9_000), (0, 2, 1));
    // Both bounds at one accept: the object bound is the one counted.
    let (page, header) = (bytes / objects, state(0, 8_000).canonical_len() - 8_000);
    let raw = (page - header as u64) as usize;
    assert_eq!(state(0, raw).canonical_len() as u64, page);
    assert_eq!(wave_ends(objects as usize + 1, raw), (1, 0, 1));
}
