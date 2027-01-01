//! A scan window hands on no byte that it has not hashed (layerfs-project#461):
//! not of an object asked for twice, and not of one it kept as a base.
use crate::{chains, metadata::MemoryMetadata};
use chains::{copy, depth, history, Shape};
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::ObjectLocation,
    pack::layout,
    port::{ObjectKey, PersistenceError},
    read::Scan,
    KeptReads, Storage, StorageError, StorageResult,
};
use std::sync::Arc;

/// A Store of `files` files of bytes that do not compress, each edited in
/// `versions - 1` places, and the newest version of each.
fn store(files: usize, versions: usize) -> (Arc<MemoryMetadata>, Vec<ObjectId>) {
    let shape = Shape {
        files,
        versions,
        size: 4_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, newest, _) = history(shape, |memory| memory);
    (memory, newest)
}

/// What one scan hands on for each of `ids`, `None` where it refuses, and how
/// many objects it hashed.
fn scan(memory: &Arc<MemoryMetadata>, ids: &[ObjectId]) -> (Vec<Option<Vec<u8>>>, u64) {
    let storage = Storage::new(memory.clone()).unwrap();
    let (mut scan, mut found) = (Scan::new().unwrap(), Vec::new());
    let mut take = |at: usize, bytes: layerfs_storage::StorageResult<&[u8]>| {
        assert_eq!(at, found.len());
        found.push(bytes.ok().map(<[u8]>::to_vec));
        true
    };
    (storage.scan(&mut scan, ids, &mut Vec::new(), &mut take)).unwrap();
    (found, scan.work.hashed)
}

/// A copy of the Store with one byte of `id`'s own record changed: the last but
/// `back`.
fn damaged(memory: &MemoryMetadata, id: ObjectId, back: usize) -> Arc<MemoryMetadata> {
    let memory = copy(memory);
    {
        let mut state = memory.state.lock().unwrap();
        let place = state.objects[&id];
        let pack = state.packs.get_mut(&place.pack_id).unwrap();
        let body = Arc::make_mut(&mut pack.body);
        let header = layout::parse_header(body).unwrap();
        let group = layout::group_view(body, header, place.group_number).unwrap();
        let word = |at: usize| u32::from_le_bytes(*body[at..].first_chunk().unwrap()) as usize;
        let ends = group.start + 4;
        let end = ends + 4 * word(group.start) + word(ends + 4 * place.record_number);
        body[end - 1 - back] ^= 0x55;
    }
    memory
}

#[test]
fn a_damaged_file_is_refused_each_time_it_is_asked_for() {
    let (memory, ids) = store(3, 1);
    let asked = [0, 1, 1, 2, 1, 0].map(|n| ids[n]);
    let (whole, hashed) = scan(&memory, &asked);
    assert!(whole.iter().all(Option::is_some));
    assert_eq!(whole[1], whole[2]);

    let (found, _) = scan(&damaged(&memory, ids[1], 40), &asked);
    for (at, found) in found.iter().enumerate() {
        match asked[at] == ids[1] {
            true => assert_eq!(*found, None, "position {at}: bytes of a damaged file"),
            false => assert_eq!(*found, whole[at], "position {at}"),
        }
    }
    assert_eq!(hashed, 6, "each answer has a hash of its own");
}

#[test]
fn a_damaged_base_is_refused_each_time_and_so_is_what_stands_on_it() {
    let (memory, ids) = store(1, 2);
    let new = ids[0];
    assert_eq!(
        depth(&memory, new),
        1,
        "the new version is a change of the old"
    );
    let old = memory.state.lock().unwrap().objects[&new].base.unwrap();
    let hurt = damaged(&memory, old, 40);
    // Each answer has a hash of its own, and so has a base before its use.
    for (asked, hashes) in [
        ([new, old, old, new], 5),
        ([old, new, old, old], 4),
        ([old, old, new, new], 4),
    ] {
        let (whole, hashed) = scan(&memory, &asked);
        for (id, found) in asked.iter().zip(&whole) {
            let first = asked.iter().position(|other| other == id).unwrap();
            assert!(found.is_some());
            assert_eq!(*found, whole[first]);
        }
        let (found, _) = scan(&hurt, &asked);
        assert_eq!(found, [None, None, None, None], "bytes of a damaged file");
        assert_eq!(hashed, hashes);
    }
}

/// What can be wrong with one stored object, or with the pack it is in.
type Damage = (&'static str, fn(&mut [u8], &mut ObjectLocation));
const DAMAGES: [Damage; 17] = [
    ("pack magic", |body, _| body[0] ^= 0x55),
    ("pack version", |body, _| body[8] ^= 0x55),
    ("group count", |body, _| {
        body[layout::HEADER_LEN - 1] ^= 0x55
    }),
    ("directory", |body, _| body[layout::HEADER_LEN + 1] ^= 0x55),
    ("record count", |body, place| {
        let at = group(body, place).0;
        body[at + 1] ^= 0x55;
    }),
    ("record end", |body, place| {
        let at = group(body, place).0 + 4 + 4 * place.record_number;
        body[at + 2] ^= 0x55;
    }),
    ("first bytes of the record", |body, place| {
        let at = group(body, place).1.start;
        body[at + 40] ^= 0x55;
    }),
    ("last bytes of the record", |body, place| {
        let at = group(body, place).1.end;
        body[at - 9] ^= 0x55;
    }),
    ("checksum of the frame", |body, place| {
        let at = group(body, place).1.end;
        body[at - 1] ^= 0x55;
    }),
    ("header of the frame", |body, place| {
        let at = group(body, place).1;
        let magic = body[at.clone()]
            .windows(4)
            .position(|bytes| bytes == [0x28, 0xb5, 0x2f, 0xfd]);
        body[at.start + magic.unwrap_or(0) + 4] ^= 0x10;
    }),
    ("second byte of the record", |body, place| {
        let at = group(body, place).1.start;
        body[at + 1] ^= 0x55;
    }),
    ("record tag", |body, place| {
        let at = group(body, place).1.start;
        body[at] = 9;
    }),
    ("group of the row", |_, place| place.group_number += 1_000),
    ("record of the row", |_, place| place.record_number += 1_000),
    ("length of the row, one more", |_, place| {
        place.canonical_length += 1
    }),
    ("length of the row, a few bytes", |_, place| {
        place.canonical_length = 3
    }),
    ("length of the row, 3 GB", |_, place| {
        place.canonical_length = 3_000_000_000
    }),
];
/// Where the group of a row starts in its pack, and its record's bytes.
fn group(body: &[u8], place: &ObjectLocation) -> (usize, std::ops::Range<usize>) {
    let header = layout::parse_header(body).unwrap();
    let group = layout::group_view(body, header, place.group_number).unwrap();
    let word = |at: usize| u32::from_le_bytes(*body[at..].first_chunk().unwrap()) as usize;
    let first = group.start + 4 + 4 * word(group.start);
    let end = |record: usize| first + word(group.start + 4 + 4 * record);
    let start = match place.record_number {
        0 => first,
        record => end(record - 1),
    };
    (group.start, start..end(place.record_number))
}
fn hurt(memory: &MemoryMetadata, id: ObjectId, damage: Damage) -> Arc<MemoryMetadata> {
    let memory = copy(memory);
    {
        let mut state = memory.state.lock().unwrap();
        let state = &mut *state;
        let place = state.objects.get_mut(&id).unwrap();
        let pack = state.packs.get_mut(&place.pack_id).unwrap();
        (damage.1)(Arc::make_mut(&mut pack.body).as_mut_slice(), place);
        // So that what is damaged is refused for itself, not for the pack it is in.
        pack.info.key = ObjectKey::for_bytes(&pack.body);
    }
    memory
}
/// One object read alone, without a window.
fn alone(memory: &Arc<MemoryMetadata>, id: ObjectId) -> StorageResult<Vec<u8>> {
    let storage = Storage::new(memory.clone()).unwrap();
    let read = storage.reader().unwrap().read_objects(&[id]);
    read.map(|mut read| read.pop().unwrap())
}
/// Five files of three versions each, newest first, and all that they stand on.
fn versions() -> (Arc<MemoryMetadata>, Vec<ObjectId>) {
    let (memory, mut ids) = store(5, 3);
    for newest in ids.clone() {
        let mut base = memory.state.lock().unwrap().objects[&newest].base;
        while let Some(id) = base {
            ids.push(id);
            base = memory.state.lock().unwrap().objects[&id].base;
        }
    }
    (memory, ids)
}
/// A window over a damaged Store gives exactly the objects that their own reads
/// give, with the right bytes, and refuses the others, `victim` among them, as
/// those reads do.
fn check(
    what: &str,
    hurt: &Arc<MemoryMetadata>,
    whole: &[Vec<u8>],
    ids: &[ObjectId],
    victim: ObjectId,
) {
    let storage = Storage::new(hurt.clone()).unwrap();
    let mut found = Vec::new();
    let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
        found.push(bytes.map(<[u8]>::to_vec));
        true
    };
    let mut scan = Scan::new().unwrap();
    (storage.scan(&mut scan, ids, &mut Vec::new(), &mut take)).unwrap();
    assert_eq!(found.len(), ids.len(), "{what}");
    for (at, ((id, found), whole)) in ids.iter().zip(&found).zip(whole).enumerate() {
        match (found, alone(hurt, *id)) {
            (Ok(found), Ok(_)) => {
                assert_eq!(found, whole, "{what}: {at} has wrong bytes");
                assert_ne!(*id, victim, "{what}: bytes of a damaged file");
            }
            (Err(found), Err(alone)) => {
                let (found, alone) = (format!("{found:?}"), format!("{alone:?}"));
                let kind = |error: &str| error.split('"').next().unwrap().to_owned();
                // This engine's own word for a lost pack is not a Store's: the
                // tests on real Stores hold the reader to theirs.
                let own = what == "pack gone";
                assert!(
                    own || kind(&found) == kind(&alone),
                    "{what}: {at} {found}, alone {alone}"
                );
                if found != alone && *id == victim {
                    println!("{what}: {found}, alone {alone}");
                }
            }
            (found, alone) => panic!("{what}: {at} is {found:?}, alone {alone:?}"),
        }
    }
}

#[test]
fn a_damaged_object_or_pack_fails_what_needs_it_and_no_other() {
    let (memory, ids) = versions();
    let whole: Vec<_> = (scan(&memory, &ids).0.into_iter())
        .map(Option::unwrap)
        .collect();
    for (id, whole) in ids.iter().zip(&whole) {
        assert!(alone(&memory, *id).unwrap().ends_with(whole));
    }
    for victim in [ids[0], ids[1], ids[6], *ids.last().unwrap()] {
        for damage in DAMAGES {
            check(
                damage.0,
                &hurt(&memory, victim, damage),
                &whole,
                &ids,
                victim,
            );
        }
        let gone = copy(&memory);
        {
            let mut state = gone.state.lock().unwrap();
            let pack = state.objects[&victim].pack_id;
            state.packs.remove(&pack);
        }
        check("pack gone", &gone, &whole, &ids, victim);
    }
}

#[test]
fn a_window_reads_on_after_a_damaged_pack() {
    let (memory, ids) = versions();
    let hurt = hurt(&memory, ids[0], DAMAGES[0]);
    let mut scan = Scan::new().unwrap();
    for (memory, right) in [(&memory, 15), (&hurt, 10), (&memory, 15)] {
        let storage = Storage::new(memory.clone()).unwrap();
        let mut given = 0;
        let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
            given += usize::from(bytes.is_ok());
            true
        };
        (storage.scan(&mut scan, &ids, &mut Vec::new(), &mut take)).unwrap();
        assert_eq!(given, right);
    }
}

/// A failure of the Store, not of a pack, fails the call as any read's does.
#[test]
fn a_failure_of_the_store_fails_the_whole_window() {
    let (memory, ids) = versions();
    let pack = memory.state.lock().unwrap().objects[&ids[0]].pack_id;
    for failure in [
        PersistenceError::Busy,
        PersistenceError::Uncertain,
        PersistenceError::BackendUnavailable,
        PersistenceError::Refused {
            status: "53300".to_owned(),
        },
    ] {
        let hurt = copy(&memory);
        hurt.state.lock().unwrap().refused = Some((pack, failure.clone()));
        let storage = Storage::new(hurt).unwrap();
        let mut take = |_: usize, _: StorageResult<&[u8]>| true;
        let answer = storage.scan(&mut Scan::new().unwrap(), &ids, &mut Vec::new(), &mut take);
        let error = answer.expect_err("the Store failed");
        assert!(layerfs_storage::read::call_failure(&error), "{error:?}");
        assert_eq!(
            format!("{error:?}"),
            format!("{:?}", StorageError::from(failure))
        );
    }
}

/// Where a listing found the files, for their lengths, a window does not ask
/// again; but one that failed there is looked up anew, and found when its row
/// was put right.
#[test]
fn a_window_goes_where_the_listing_found_the_files_until_one_fails() {
    let (memory, ids) = store(12, 1);
    let (right, beside) = {
        let state = memory.state.lock().unwrap();
        (state.objects[&ids[5]], state.objects[&ids[6]])
    };
    let put = |row| {
        (memory.state.lock().unwrap().objects).insert(ids[5], row);
    };
    let mut wrong = right;
    (wrong.group_number, wrong.record_number) = (beside.group_number, beside.record_number);
    wrong.pack_id = beside.pack_id;
    put(wrong);
    let storage = Storage::new(memory.clone()).unwrap();
    let (mut kept, mut window) = (KeptReads::new(), Scan::new().unwrap());
    storage.lengths_kept(&mut kept, &ids).unwrap();
    put(right);
    let mut read = || {
        memory.calls.lock().unwrap().clear();
        let places = storage.places(&ids).unwrap().unwrap();
        let calls = memory.calls.lock().unwrap();
        let asked: usize = calls.iter().map(|(_, count)| count).sum();
        drop(calls);
        assert_eq!(storage.load(&mut window, &ids, &places).unwrap(), ids.len());
        let mut failed = Vec::new();
        let mut take = |at: usize, bytes: StorageResult<&[u8]>| {
            if bytes.is_err() {
                failed.push(at);
            }
            true
        };
        window.unpack(0, ids.len(), &mut take);
        assert_eq!(window.failed(), !failed.is_empty());
        storage.doubt_window(&window);
        (asked, failed)
    };
    assert_eq!(read(), (0, vec![5]));
    assert_eq!(read(), (ids.len(), vec![]));
}

/// Cross-depth and forward-slot shared bases dropped by `cut` must never leave
/// unread `scan.known` entries that trigger spurious Zstandard frame bounds errors.
#[test]
fn shared_base_dropped_by_cut_is_rebuilt_without_frame_error() {
    let (memory, ids) = store(3, 3);
    let newest = ids[0];
    let mid = memory.state.lock().unwrap().objects[&newest].base.unwrap();
    let root_base = memory.state.lock().unwrap().objects[&mid].base.unwrap();
    // Construct a tiny window where depth-0 `mid` reaches `root_base` (slot 1)
    // and depth-1 `newest -> mid` reaches `root_base` (slot 0) under tight `keep`.
    let storage = Storage::new(memory.clone()).unwrap();
    for keep in [1usize, 1024, 4_000, 5_000, 8_000, 12_000, 64_000] {
        for asked in [
            vec![newest, mid, ids[1], ids[2]],
            vec![ids[1], newest, mid, root_base],
            vec![newest, ids[1], mid, ids[2]],
        ] {
            let mut scan = Scan::sized(1024 * 1024, keep).unwrap();
            let mut out = Vec::new();
            let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
                out.push(bytes.expect("valid data must not fail").to_vec());
                true
            };
            storage
                .scan(&mut scan, &asked, &mut Vec::new(), &mut take)
                .unwrap();
            assert_eq!(out.len(), asked.len(), "keep={keep}");
            for (id, got) in asked.iter().zip(&out) {
                assert!(
                    alone(&memory, *id).unwrap().ends_with(got),
                    "keep={keep} id={id:?}"
                );
            }
        }
    }
}

/// When an earlier-depth node `f2` at `slot >= cut` loses its base `c` due to `cut`
/// and a later-depth node `a` at `slot < cut` references `f2`, `gather_with_packs`
/// must rebuild `f2` and `c` rather than leaving `c` unread (R2-F1 / R2-N1).
#[test]
fn earlier_depth_cut_node_referenced_later_rebuilds_dropped_base() {
    let (memory, ids) = store(3, 4);
    let f0 = ids[0];
    let a = memory.state.lock().unwrap().objects[&f0].base.unwrap();
    let f2 = memory.state.lock().unwrap().objects[&a].base.unwrap();
    let c = memory.state.lock().unwrap().objects[&f2].base.unwrap();
    let _ = c;
    let storage = Storage::new(memory.clone()).unwrap();
    let mut keeps = vec![1usize];
    keeps.extend((1024..=20_480).step_by(1024));
    for keep in keeps {
        for asked in [vec![f0, ids[1], f2], vec![f0, ids[1], ids[2], f2]] {
            let mut scan = Scan::sized(1024 * 1024, keep).unwrap();
            let mut out = Vec::new();
            let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
                out.push(bytes.expect("valid DAG must not fail").to_vec());
                true
            };
            storage
                .scan(&mut scan, &asked, &mut Vec::new(), &mut take)
                .unwrap();
            assert_eq!(out.len(), asked.len(), "scan keep={keep}");
            for (id, got) in asked.iter().zip(&out) {
                assert!(
                    alone(&memory, *id).unwrap().ends_with(got),
                    "scan keep={keep} id={id:?}"
                );
            }

            let mut kept = KeptReads::new();
            let mut window = Scan::sized(1024 * 1024, keep).unwrap();
            let places = storage.places(&asked).unwrap().unwrap();
            let mut done = 0usize;
            while done < asked.len() {
                let batch = storage
                    .load_kept(&mut kept, &mut window, &asked[done..], &places[done..])
                    .unwrap();
                assert!(batch > 0, "load_kept stalled keep={keep}");
                window.unpack(0, batch, &mut |at, bytes| {
                    let got = bytes.expect("load_kept valid DAG must not fail");
                    assert!(
                        alone(&memory, asked[done + at]).unwrap().ends_with(got),
                        "load_kept keep={keep} id={:?}",
                        asked[done + at]
                    );
                    true
                });
                done += batch;
            }
        }
    }
}

/// When one wanted item in a pack fails integrity verification inside `load_kept`,
/// the pack body is evicted from `KeptReads` by `doubt_window_kept` and `doubt_window`
/// drops any cached payload directory so a repaired pack reads cleanly.
#[test]
fn partial_pack_corruption_is_not_cached_in_kept_reads() {
    let (memory, ids) = store(4, 1);
    let victim = ids[1];
    let hurt = damaged(&memory, victim, 40);
    let storage_hurt = Storage::new(hurt).unwrap();
    let (mut kept, mut window) = (KeptReads::new(), Scan::new().unwrap());
    let places = storage_hurt.places(&ids).unwrap().unwrap();
    let done = storage_hurt
        .load_kept(&mut kept, &mut window, &ids, &places)
        .unwrap();
    assert_eq!(done, ids.len());
    let mut outcomes = Vec::new();
    window.unpack(0, done, &mut |at, bytes| {
        outcomes.push((at, bytes.is_ok()));
        true
    });
    assert!(outcomes.iter().any(|(at, ok)| *at == 1 && !ok));
    storage_hurt.doubt_window_kept(&window, Some(&mut kept));
    assert_eq!(kept.retained_bytes(), 0);
    // Re-reading the healthy Store through the same `KeptReads` returns all bytes.
    let storage_ok = Storage::new(memory.clone()).unwrap();
    let places_ok = storage_ok.places(&ids).unwrap().unwrap();
    let done_ok = storage_ok
        .load_kept(&mut kept, &mut window, &ids, &places_ok)
        .unwrap();
    assert_eq!(done_ok, ids.len());
    let mut ok_count = 0usize;
    window.unpack(0, done_ok, &mut |at, bytes| {
        let got = bytes.expect("repaired pack must verify");
        assert!(alone(&memory, ids[at]).unwrap().ends_with(got));
        ok_count += 1;
        true
    });
    assert_eq!(ok_count, ids.len());
}

/// Seeded random orderings of multi-version delta chains under tight `keep`
/// bounds must match individual `alone()` reads byte-for-byte.
#[test]
fn random_delta_chains_under_tight_keep_match_alone() {
    let seed: u64 = 0x549d_e17a_0001;
    println!("scan_checks random seed: {seed:#x}");
    let mut state = seed;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let (memory, mut pool) = versions();
    let expected: Vec<Vec<u8>> = pool.iter().map(|id| alone(&memory, *id).unwrap()).collect();
    let by_id: std::collections::BTreeMap<ObjectId, Vec<u8>> =
        pool.iter().copied().zip(expected).collect();
    let storage = Storage::new(memory).unwrap();
    for round in 0..24 {
        let len = (next() % 10 + 1) as usize;
        let mut asked = Vec::with_capacity(len);
        for _ in 0..len {
            asked.push(pool[(next() as usize) % pool.len()]);
        }
        let window = [2_048usize, 8_192, 32_768][(next() as usize) % 3];
        let keep = [1usize, 3_500, 6_000, 12_000][(next() as usize) % 4];
        let mut scan = Scan::sized(window, keep).unwrap();
        let mut got = Vec::new();
        let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
            got.push(bytes.expect("valid random delta chain").to_vec());
            true
        };
        storage
            .scan(&mut scan, &asked, &mut Vec::new(), &mut take)
            .unwrap();
        assert_eq!(got.len(), asked.len(), "round={round}");
        for (id, payload) in asked.iter().zip(&got) {
            assert!(
                by_id[id].ends_with(payload),
                "round={round} window={window} keep={keep} id={id:?}"
            );
        }
        // Rotate pool deterministically to vary slot ordering across rounds.
        let shift = (next() as usize) % pool.len();
        pool.rotate_left(shift);
    }
}
