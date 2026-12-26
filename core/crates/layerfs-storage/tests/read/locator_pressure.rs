//! Count/cause fixture for locator retention at the existing 4096-entry bound.
use crate::chains;
use crate::metadata;
#[path = "../support/mod.rs"]
pub(crate) mod support;
use layerfs_content::{
    inode_leaf::{
        encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeMetadata, InodeValue,
    },
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{policy, Storage};
use std::sync::Arc;

#[test]
fn pressure_admission_preserves_an_unrequested_positive_locator() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let mut objects: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 + 1)
        .map(|n| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&n.to_be_bytes()).unwrap(),
            )
            .unwrap()
        })
        .collect();
    let save = writer.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    objects.sort_by_key(FinalizedObject::id);
    let reading = Storage::new(metadata.clone()).unwrap();
    let reader = reading.reader().unwrap();
    let ids: Vec<_> = objects[..policy::READ_OBJECT_LIMIT]
        .iter()
        .map(FinalizedObject::id)
        .collect();
    let actual = reader.read_objects(&ids).unwrap();
    assert_eq!(
        actual,
        objects[..policy::READ_OBJECT_LIMIT]
            .iter()
            .map(|o| o.canonical().to_vec())
            .collect::<Vec<_>>()
    );
    metadata.calls.lock().unwrap().clear();
    let miss = &objects[policy::READ_OBJECT_LIMIT];
    assert_eq!(
        reader.read_objects(&[miss.id()]).unwrap(),
        vec![miss.canonical().to_vec()]
    );
    let retained = &objects[policy::READ_OBJECT_LIMIT - 1];
    assert_eq!(
        reader.read_objects(&[retained.id()]).unwrap(),
        vec![retained.canonical().to_vec()]
    );
    let requests: Vec<_> = metadata
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| *name == "locate")
        .copied()
        .collect();
    eprintln!("DIAGNOSTIC locator-pressure requests={requests:?}");
    assert_eq!(requests, vec![("locate", 1)]);
    assert_eq!(reading.diagnostics().locator_evictions, 1);
}

#[test]
fn second_chance_breaks_repeated_low_key_victim_churn() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let mut objects: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 + 1)
        .map(|n| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&n.to_be_bytes()).unwrap(),
            )
            .unwrap()
        })
        .collect();
    let save = writer.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    objects.sort_by_key(FinalizedObject::id);
    let reading = Storage::new(metadata.clone()).unwrap();
    let reader = reading.reader().unwrap();
    let ids: Vec<_> = objects[..policy::READ_OBJECT_LIMIT]
        .iter()
        .map(FinalizedObject::id)
        .collect();
    let actual = reader.read_objects(&ids).unwrap();
    assert_eq!(
        actual,
        objects[..policy::READ_OBJECT_LIMIT]
            .iter()
            .map(|o| o.canonical().to_vec())
            .collect::<Vec<_>>()
    );
    metadata.calls.lock().unwrap().clear();
    let miss = &objects[policy::READ_OBJECT_LIMIT];
    assert_eq!(
        reader.read_objects(&[miss.id()]).unwrap(),
        vec![miss.canonical().to_vec()]
    );
    let retained = &objects[0];
    assert_eq!(
        reader.read_objects(&[retained.id()]).unwrap(),
        vec![retained.canonical().to_vec()]
    );
    for _ in 0..16 {
        for object in [&objects[1], &objects[0]] {
            assert_eq!(
                reader.read_objects(&[object.id()]).unwrap(),
                vec![object.canonical().to_vec()]
            );
        }
    }
    let requests: Vec<_> = metadata
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| *name == "locate")
        .copied()
        .collect();
    eprintln!("DIAGNOSTIC locator-pressure requests={requests:?}");
    assert_eq!(requests, vec![("locate", 1); 3]);
    assert_eq!(reading.diagnostics().locator_evictions, 3);
    assert!(
        reading.diagnostics().locator_eviction_probes <= 2 * policy::READ_OBJECT_LIMIT as u64 + 3
    );
    assert!(
        reading.diagnostics().locator_bookkeeping_live_peak_bytes
            <= policy::READ_OBJECT_LIMIT as u64 * 8 + 64
    );
}

#[test]
fn a_network_batched_reader_prefers_an_authoritative_inode_locator_at_the_same_bound() {
    let memory = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(memory.clone()).unwrap();
    let value = encode_inode_value(InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(b"content"),
        metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
    });
    let inode = (1..=32)
        .map(|serial| {
            let leaf = InodeLeaf {
                subtree_bytes: layerfs_content::inode_leaf::LEAF_ROW_BYTES as u64,
                rows: vec![InodeLeafRow { serial, value }],
            };
            FinalizedObject::new(ObjectRole::InodeLeaf, leaf.encode().unwrap()).unwrap()
        })
        .min_by_key(FinalizedObject::id)
        .unwrap();
    // Make the inode the first unprotected candidate in object-id order.
    let payloads: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 * 2)
        .map(|serial| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&serial.to_be_bytes()).unwrap(),
            )
            .unwrap()
        })
        .filter(|object| object.id() > inode.id())
        .take(policy::READ_OBJECT_LIMIT)
        .collect();
    assert_eq!(payloads.len(), policy::READ_OBJECT_LIMIT);
    let save = writer.begin_save().unwrap();
    for object in std::iter::once(&inode).chain(&payloads) {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();

    let fill: Vec<_> = std::iter::once(&inode)
        .chain(&payloads[..policy::READ_OBJECT_LIMIT - 1])
        .map(FinalizedObject::id)
        .collect();
    let miss = payloads.last().unwrap();
    let mut peaks = Vec::new();
    for (batched, prefer_inodes) in [(false, true), (true, false), (true, true)] {
        let mut provider = chains::ChainProvider::new(memory.clone());
        provider.chains = false;
        provider.batched = batched;
        let provider = Arc::new(provider);
        let reading = Storage::new(provider.clone()).unwrap();
        let reading = if prefer_inodes {
            reading.retaining_inode_locators()
        } else {
            reading
        };
        let reader = reading.reader().unwrap();
        reader.read_objects(&fill).unwrap();
        provider.asked.lock().unwrap().clear();

        assert_eq!(
            reader.read_objects(&[miss.id()]).unwrap(),
            vec![miss.canonical().to_vec()]
        );
        assert_eq!(reading.diagnostics().locator_evictions, 1);
        assert_eq!(
            reader.read_objects(&[inode.id()]).unwrap(),
            vec![inode.canonical().to_vec()]
        );

        let mut expected = vec![vec![miss.id()]];
        if !(batched && prefer_inodes) {
            expected.push(vec![inode.id()]);
        }
        assert_eq!(*provider.asked.lock().unwrap(), expected);
        peaks.push(reading.diagnostics().locator_bookkeeping_live_peak_bytes);
    }
    assert_eq!(peaks, [peaks[0]; 3]);
}

#[test]
fn an_open_save_answers_its_ring_winner_without_a_locate() {
    let object = |raw: &[u8]| {
        FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(raw)).unwrap()
    };
    let (raw, winner) = (1..=32)
        .map(|n| {
            let mut raw = support::noise(8_000);
            raw[40] ^= n;
            let winner = object(&raw);
            (raw, winner)
        })
        .min_by_key(|(_, winner)| winner.id())
        .unwrap();
    let mut changed = raw;
    changed[80] ^= 0x51;
    let related = object(&changed);

    let pressure: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64 * 2)
        .map(|serial| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&serial.to_be_bytes()).unwrap(),
            )
            .unwrap()
        })
        .filter(|row| row.id() > winner.id())
        .take(policy::READ_OBJECT_LIMIT)
        .collect();
    assert_eq!(pressure.len(), policy::READ_OBJECT_LIMIT);
    let ids: Vec<_> = pressure[..policy::READ_OBJECT_LIMIT - 1]
        .iter()
        .map(FinalizedObject::id)
        .collect();

    for captured in [false, true] {
        let memory = Arc::new(metadata::MemoryMetadata::default());
        let writer = Storage::new(memory.clone()).unwrap();
        let seed = writer.begin_save().unwrap();
        for row in &pressure {
            seed.accept(row.clone()).unwrap();
        }
        seed.finish().unwrap();

        let mut provider = chains::ChainProvider::new(memory.clone());
        provider.chains = false;
        provider.batched = true;
        let provider = Arc::new(provider);
        let storage = Storage::new(provider.clone())
            .unwrap()
            .retaining_inode_locators();
        let save = storage.begin_save().unwrap();
        let mut sink = if captured {
            save.captured_sink()
        } else {
            save.sink()
        };
        sink.accept(winner.clone()).unwrap();
        sink.accept(related.clone()).unwrap();
        // Forces one wave. The related file waits for its FULL base, so the
        // acknowledged publication carries the winner and its signature.
        for _ in 0..policy::BATCH_OBJECT_LIMIT - 1 {
            sink.accept(pressure[0].clone()).unwrap();
        }
        assert!(memory
            .state
            .lock()
            .unwrap()
            .signatures
            .values()
            .any(|signature| signature.object_id == winner.id()));

        let reader = storage.reader().unwrap();
        reader.read_objects(&ids).unwrap();
        provider.asked.lock().unwrap().clear();
        let miss = pressure.last().unwrap().id();
        reader.read_objects(&[miss]).unwrap();
        assert_eq!(
            reader.read_objects(&[winner.id()]).unwrap(),
            vec![winner.canonical().to_vec()]
        );

        // #414: the open Save's window answers its winner, captured or not
        // (before, only a captured winner's extra clock pass kept it, and
        // a plain Save's winner was located again: 2 → 1 locates).
        assert_eq!(*provider.asked.lock().unwrap(), vec![vec![miss]]);
    }
}

/// A mount lists more files than the cache holds locators for and reads each
/// once, in the listing's order, a window behind it. What it has read makes
/// room first, so no file read later is located a second time.
#[test]
fn files_already_read_make_room_before_files_still_to_be_read() {
    const FILES: usize = policy::READ_OBJECT_LIMIT * 2;
    const WINDOW: usize = 512;
    const READ: usize = 32;
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let files: Vec<_> = (1..=FILES as u64)
        .map(|n| {
            let canonical = support::assembled_small_object(&n.to_be_bytes());
            FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
        })
        .collect();
    let save = writer.begin_save().unwrap();
    for file in &files {
        save.accept(file.clone()).unwrap();
    }
    save.finish().unwrap();
    let ids: Vec<_> = files.iter().map(FinalizedObject::id).collect();
    let reading = Storage::new(metadata.clone()).unwrap();
    let mut kept = layerfs_storage::KeptReads::new();
    let check = |at: usize, bytes: &[u8]| assert_eq!(bytes, files[at].canonical());
    let locates = || {
        let calls = metadata.calls.lock().unwrap();
        let locates = calls.iter().filter(|(name, _)| *name == "locate");
        locates.map(|(_, asked)| asked).sum::<usize>()
    };
    metadata.calls.lock().unwrap().clear();

    // The listing runs 3,072 files ahead of the reads.
    let ahead = policy::READ_OBJECT_LIMIT * 3 / 4;
    let mut read = 0;
    for (window, listed) in ids.chunks(WINDOW).enumerate() {
        reading.lengths_kept(&mut kept, listed).unwrap();
        let due = ((window + 1) * WINDOW).saturating_sub(ahead);
        while read < due {
            let batch = &ids[read..read + READ];
            // Both of a mount's reads: several files at once, and one alone.
            if (read / READ) % 2 == 0 {
                let each = reading.read_each_kept(&mut kept, batch).unwrap();
                for (at, bytes) in each.into_iter().enumerate() {
                    check(read + at, &bytes.unwrap());
                }
            } else {
                for (at, id) in batch.iter().enumerate() {
                    let one = reading.read_kept(&mut kept, &[*id], usize::MAX).unwrap();
                    check(read + at, &one[0]);
                }
            }
            read += READ;
        }
    }
    assert!(read >= FILES - ahead && read > policy::READ_OBJECT_LIMIT);
    assert_eq!(
        locates(),
        FILES,
        "each file is located once, by the listing"
    );
    assert!(reading.diagnostics().locator_evictions >= (FILES - policy::READ_OBJECT_LIMIT) as u64);
}

/// The same with files stored as deltas. A located file has its chain for as
/// long as its locator, however many came after it, so its base's group comes
/// with its own and none is fetched by itself.
#[test]
fn a_file_still_to_be_read_keeps_the_chain_it_was_located_with() {
    const BASES: u64 = 64;
    const FILES: u64 = policy::READ_OBJECT_LIMIT as u64 * 2;
    const WINDOW: usize = 512;
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let saved = |files: &mut dyn Iterator<Item = (Vec<u8>, Option<ObjectId>)>| {
        let save = writer.begin_save().unwrap();
        let ids: Vec<_> = files
            .map(|(bytes, base)| {
                let canonical = support::assembled_small_object(&bytes);
                let mut file = FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap();
                if let Some(base) = base {
                    let base = AdvisoryPredecessors::explicit(base).unwrap();
                    file = file.with_predecessors(base);
                }
                let id = file.id();
                save.accept(file).unwrap();
                id
            })
            .collect();
        save.finish().unwrap();
        ids
    };
    // Hashes: they do not compress.
    let noise = |n: u64| -> Vec<u8> {
        let part = |at: u64| ObjectId::for_bytes(&[n.to_le_bytes(), at.to_le_bytes()].concat());
        (0..24).flat_map(|at| *part(at).as_bytes()).collect()
    };
    let bases = saved(&mut (0..BASES).map(|n| (noise(n), None)));
    let files = saved(&mut (0..FILES).map(|n| {
        let mut bytes = noise(n % BASES);
        bytes[300..308].copy_from_slice(&(n + 1).to_be_bytes());
        (bytes, Some(bases[(n % BASES) as usize]))
    }));
    assert!(files.iter().all(|id| chains::depth(&metadata, *id) == 1));

    let mut provider = chains::ChainProvider::new(metadata);
    provider.batched = true;
    let reading = Storage::new(Arc::new(provider)).unwrap();
    reading.set_strict_hints(true);
    let mut kept = layerfs_storage::KeptReads::new();
    // The listing runs 3,072 files ahead of the reads.
    let ahead = policy::READ_OBJECT_LIMIT * 3 / 4 / WINDOW;
    let listings: Vec<_> = files.chunks(WINDOW).collect();
    for (window, listed) in listings.iter().enumerate() {
        reading.lengths_kept(&mut kept, listed).unwrap();
        if window < ahead {
            continue;
        }
        for batch in listings[window - ahead].chunks(32) {
            let read = reading.read_kept(&mut kept, batch, usize::MAX).unwrap();
            for (id, bytes) in batch.iter().zip(read) {
                assert_eq!(ObjectId::for_bytes(&bytes), *id);
            }
        }
    }
    let work = reading.diagnostics();
    assert!(work.locator_evictions >= policy::READ_OBJECT_LIMIT as u64);
    assert_eq!(work.locate, listings.len() as u64);
    assert_eq!(work.chain_unhinted_roots, 0);
    assert_eq!(work.read_pack_selections, 0);
}

/// The same with the chunks of a file that was read before the listing. They
/// came with their locates, group by group, and left no locators.
#[test]
fn chunks_already_read_take_no_room_from_files_still_to_be_read() {
    const CHUNKS: u64 = policy::READ_OBJECT_LIMIT as u64 / 4;
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let save = writer.begin_save().unwrap();
    let accepted = |role, canonical: Vec<u8>| {
        let object = FinalizedObject::new(role, canonical).unwrap();
        save.accept(object.clone()).unwrap();
        object.id()
    };
    for n in 0..CHUNKS {
        // 2 KiB of hashes: they do not compress, and about 24 fill a group.
        let part = |at: u64| ObjectId::for_bytes(&[n.to_le_bytes(), at.to_le_bytes()].concat());
        let bytes: Vec<u8> = (0..64).flat_map(|at| *part(at).as_bytes()).collect();
        let chunk = layerfs_content::file::mapping::encode_chunk_object(&bytes);
        accepted(ObjectRole::Chunk, chunk.unwrap());
    }
    let files: Vec<_> = (0..policy::READ_OBJECT_LIMIT as u64)
        .map(|n| {
            let canonical = support::assembled_small_object(&n.to_be_bytes());
            accepted(ObjectRole::WholeFile, canonical)
        })
        .collect();
    save.finish().unwrap();
    let mut chunks: Vec<_> = (metadata.state.lock().unwrap().objects.values().copied())
        .filter(|row| row.role == ObjectRole::Chunk)
        .collect();
    chunks.sort_by_key(|row| (row.pack_id, row.group_number, row.record_number));
    let mut provider = chains::ChainProvider::new(metadata);
    provider.batched = true;
    provider.carries = true;
    let provider = Arc::new(provider);
    let reading = Storage::new(provider.clone()).unwrap();
    let mut kept = layerfs_storage::KeptReads::new();
    let place = |row: &layerfs_storage::location::ObjectLocation| (row.pack_id, row.group_number);
    for group in chunks.chunk_by(|one, next| place(one) == place(next)) {
        let ids: Vec<_> = group.iter().map(|row| row.object_id).collect();
        reading.read_kept(&mut kept, &ids, usize::MAX).unwrap();
    }
    let work = reading.diagnostics();
    assert!(work.located_group_packs > 0 && work.group_reads == 0);
    for listed in files.chunks(512) {
        reading.lengths_kept(&mut kept, listed).unwrap();
    }
    provider.asked.lock().unwrap().clear();
    for batch in files.chunks(32) {
        for (id, bytes) in batch
            .iter()
            .zip(reading.read_each_kept(&mut kept, batch).unwrap())
        {
            assert_eq!(ObjectId::for_bytes(&bytes.unwrap()), *id);
        }
    }
    assert_eq!(*provider.asked.lock().unwrap(), Vec::<Vec<ObjectId>>::new());
    assert_eq!(reading.diagnostics().locator_evictions, 0);
}
