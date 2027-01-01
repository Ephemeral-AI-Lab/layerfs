//! Chunks rebuilt from the groups that come with a read's locate reply: no
//! group read follows, the same failures reach the caller, and what the reply
//! does not carry is read as before.
use crate::{chains, metadata::MemoryMetadata};

use chains::{copy, history, history_with, read, ChainProvider, Lent, Shape};
use layerfs_content::{
    file::mapping::encode_chunk_object, object::codec::encode_bytes_object, FinalizedObject,
    ObjectId, ObjectRole,
};
use layerfs_storage::{
    location::ObjectLocation,
    pack::layout,
    policy::{LOCATED_GROUP_BYTES, LOCATED_GROUP_OBJECTS, READ_OBJECT_LIMIT},
    port::PackPersistence,
    Diagnostics, KeptReads, Storage, StorageError, StorageResult,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// Two versions of one file of fewer than 32 chunks, as many as a locate may
/// name to be carried groups, in several packs; the second version edits a few
/// bytes, so one of its chunks is a delta.
const LARGE: Shape = Shape {
    files: 1,
    versions: 2,
    size: 520_000,
    rewrite: false,
    reopen: None,
};

/// Makes the groups a reply lends false in one way.
type Edit = Box<dyn FnMut(&mut Vec<Lent>) + Send>;

fn chunks(memory: &MemoryMetadata) -> Vec<ObjectLocation> {
    let state = memory.state.lock().unwrap();
    let mut rows: Vec<_> = (state.objects.values().copied())
        .filter(|row| row.role == ObjectRole::Chunk)
        .collect();
    rows.sort_by_key(|row| (row.pack_id, row.group_number, row.record_number));
    rows
}
fn ids(rows: &[ObjectLocation]) -> Vec<ObjectId> {
    rows.iter().map(|row| row.object_id).collect()
}
fn carrying(memory: &MemoryMetadata) -> ChainProvider {
    let mut provider = ChainProvider::new(copy(memory));
    provider.batched = true;
    provider.carries = true;
    provider
}
/// What a mount's reader answers for `ids`, with its counts.
fn mounted(
    port: Arc<dyn PackPersistence>,
    ids: &[ObjectId],
) -> (StorageResult<Vec<Vec<u8>>>, Diagnostics) {
    let storage = Storage::new(port).unwrap();
    storage.set_strict_hints(true);
    let read = storage.read_kept(&mut KeptReads::new(), ids, usize::MAX);
    (read, storage.diagnostics())
}
fn save(storage: &Storage, objects: Vec<FinalizedObject>) {
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
}

#[test]
fn chunks_that_came_with_the_locate_need_no_further_call() {
    let size = 1_100_000;
    let (memory, _, _) = history(Shape { size, ..LARGE }, |m| m);
    let full: Vec<_> = (chunks(&memory).into_iter())
        .filter(|row| row.base.is_none())
        .collect();
    // As many as a locate may name, on both sides of the first pack's end.
    let end = full.partition_point(|row| row.pack_id == full[0].pack_id);
    let from = end.saturating_sub(LOCATED_GROUP_OBJECTS / 2);
    let rows = &full[from..from + LOCATED_GROUP_OBJECTS];
    let packs: BTreeSet<_> = rows.iter().map(|row| row.pack_id).collect();
    assert!(packs.len() > 1, "chunks of several packs");
    // Asked for in no physical order, answered in the order asked.
    let mut wanted = ids(rows);
    wanted.reverse();
    let (expected, _) = read(copy(&memory), &wanted, true);
    let provider = Arc::new(carrying(&memory));
    let (got, work) = mounted(provider.clone(), &wanted);
    assert_eq!(got.unwrap(), expected.unwrap());
    assert_eq!(work.locate, 1);
    assert_eq!(work.located_group_packs, packs.len() as u64);
    assert!(work.located_group_bytes > 0);
    assert_eq!(
        (work.group_reads, work.read_packs, work.read_pack_selections),
        (0, 0, 0)
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 0);
}

#[test]
fn a_delta_and_a_sparse_pack_are_read_as_before() {
    let (memory, _, _) = history(LARGE, |m| m);
    let all = chunks(&memory);
    assert!(all.iter().any(|row| row.base.is_some()), "one delta chunk");
    let (expected, _) = read(copy(&memory), &ids(&all), true);
    let (got, work) = mounted(Arc::new(carrying(&memory)), &ids(&all));
    assert_eq!(got.unwrap(), expected.unwrap());
    assert!(work.located_group_packs > 0 && work.group_reads > 0);
    // A provider that lends a delta's group gives the reader nothing it can
    // rebuild alone: the ordinary read follows the base.
    let delta: Vec<_> = (all.iter().copied())
        .filter(|row| row.base.is_some())
        .collect();
    let provider = carrying(&memory);
    let state = memory.state.lock().unwrap();
    let body = state.packs[&delta[0].pack_id].body.clone();
    drop(state);
    let header = layerfs_storage::pack::layout::parse_header(&body).unwrap();
    let lent: Lent = (
        delta[0].pack_id,
        header.body_offset,
        body[header.body_offset..].to_vec(),
    );
    *provider.edit_lent.lock().unwrap() = Some(Box::new(move |out| *out = vec![lent.clone()]));
    let (expected, _) = read(copy(&memory), &ids(&delta), true);
    let (got, work) = mounted(Arc::new(provider), &ids(&delta));
    assert_eq!(got.unwrap(), expected.unwrap());
    assert_eq!(work.located_group_packs, 1);
    assert!(work.group_reads > 0);
    // Every second group of a pack: no run, so exact ranges as before.
    let first = all[0].pack_id;
    let sparse: Vec<_> = (all.iter().copied())
        .filter(|row| row.pack_id == first && row.group_number % 2 == 0)
        .collect();
    let (got, work) = mounted(Arc::new(carrying(&memory)), &ids(&sparse));
    assert_eq!(
        got.unwrap(),
        read(copy(&memory), &ids(&sparse), true).0.unwrap()
    );
    assert_eq!((work.located_group_packs, work.group_reads), (0, 1));
    assert!(work.group_read_ranges > 1);
}

#[test]
fn a_group_read_in_part_stays_for_the_rest_of_its_chunks() {
    let (memory, _, _) = history(LARGE, |m| m);
    let at = |row: &ObjectLocation| (row.pack_id, row.group_number);
    let all: Vec<_> = (chunks(&memory).into_iter())
        .filter(|row| row.base.is_none())
        .collect();
    let pack: Vec<_> = (all.iter().copied())
        .filter(|row| row.pack_id == all[0].pack_id)
        .collect();
    let group: Vec<_> = (pack.iter().copied())
        .filter(|row| at(row) == at(&pack[0]))
        .collect();
    assert!(group.len() > 1 && pack.len() > group.len());
    let storage = Storage::new(Arc::new(carrying(&memory))).unwrap();
    storage.set_strict_hints(true);
    let mut kept = KeptReads::new();
    let mut read = |rows: &[ObjectLocation]| {
        let before = storage.diagnostics();
        let got = storage.read_kept(&mut kept, &ids(rows), usize::MAX);
        for (row, bytes) in rows.iter().zip(&got.unwrap()) {
            assert_eq!(ObjectId::for_bytes(bytes), row.object_id);
        }
        let after = storage.diagnostics();
        assert_eq!(after.group_reads, before.group_reads);
        let lent = after.located_group_bytes - before.located_group_bytes;
        (lent as usize, kept.retained_bytes())
    };
    // One chunk after another: the group comes with the first alone.
    let (first, held) = read(&group[..1]);
    assert!(first > 0 && held == first, "{first} lent, {held} held");
    for row in &group[1..] {
        assert_eq!(read(&[*row]), (0, held));
    }
    // A larger demand is lent the groups behind it. It takes all of them, so
    // none is kept.
    let (rest, held_then) = read(&pack);
    assert!(
        rest > 0 && held_then == held,
        "{rest} lent, {held_then} held"
    );
}

#[test]
fn chunks_read_again_take_as_many_calls_as_the_first_time_or_fewer() {
    // Random bytes: a demand that takes all chunks of a group leaves the
    // reader neither its bytes nor, when they came with the locate, the
    // chunks' locators.
    let new = |size: usize| {
        let shape = Shape {
            versions: 1,
            size,
            ..LARGE
        };
        history(shape, |m| m).0
    };
    // How many ids each locate of a new reader names, and its group reads.
    let calls = |memory: &MemoryMetadata, demands: [&[ObjectLocation]; 2]| {
        let provider = Arc::new(carrying(memory));
        let storage = Storage::new(provider.clone()).unwrap();
        storage.set_strict_hints(true);
        let mut kept = KeptReads::new();
        for rows in demands {
            let got = storage.read_kept(&mut kept, &ids(rows), usize::MAX);
            for (row, bytes) in rows.iter().zip(&got.unwrap()) {
                assert_eq!(ObjectId::for_bytes(bytes), row.object_id);
            }
        }
        let asked: Vec<_> = (provider.asked.lock().unwrap().iter())
            .map(Vec::len)
            .collect();
        (asked, storage.diagnostics().group_reads)
    };
    let memory = new(520_000);
    let all = chunks(&memory);
    let middle = all[all.len() / 2].pack_id;
    let half: Vec<_> = (all.iter().copied())
        .filter(|row| row.pack_id < middle)
        .collect();
    let (every, some) = (all.len(), half.len());
    assert!(some > 0 && some < every);
    assert_eq!(calls(&memory, [&half, &half]), (vec![some, some], 0));
    assert_eq!(calls(&memory, [&half, &all]), (vec![some, every], 0));
    // A locate of more chunks carries no groups. Their locators stay, and of
    // their groups what the reader has room for: read again they take the group
    // reads of the others alone.
    let memory = new(9_000_000);
    let all = chunks(&memory);
    let more = &all[..LOCATED_GROUP_OBJECTS + 1];
    assert_eq!(calls(&memory, [more, more]), (vec![more.len()], 1));
    let (_, once) = calls(&memory, [&all, &[]]);
    assert!(once > 1);
    assert_eq!(calls(&memory, [&all, &all]), (vec![all.len()], 2 * once));
}

/// `count` chunks of numbered lines, as in a log: they are stored in about a
/// thirtieth of their bytes.
fn text_chunks(count: usize) -> Vec<FinalizedObject> {
    let chunk = |at: usize| {
        let lines = (at * 600..(at + 1) * 600)
            .flat_map(|n| format!("line {n} of a large text file\n").into_bytes());
        let canonical = encode_chunk_object(&lines.collect::<Vec<_>>()).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    (0..count).map(chunk).collect()
}

#[test]
fn chunks_that_compress_well_leave_nothing_with_the_reader() {
    // Kept, their groups or their locators would lie between the chunks in the
    // daemon's heap, which could then not shrink when the chunks go.
    let memory = Arc::new(MemoryMetadata::default());
    save(
        &Storage::new(memory.clone()).unwrap(),
        text_chunks(LOCATED_GROUP_OBJECTS),
    );
    let rows = chunks(&memory);
    let groups: BTreeSet<_> = (rows.iter())
        .map(|row| (row.pack_id, row.group_number))
        .collect();
    assert!(
        rows.len() == LOCATED_GROUP_OBJECTS && groups.len() > 1,
        "{groups:?}"
    );
    let storage = Storage::new(Arc::new(carrying(&memory))).unwrap();
    storage.set_strict_hints(true);
    let mut kept = KeptReads::new();
    let first = storage.read_kept(&mut kept, &ids(&rows), usize::MAX);
    let once = storage.diagnostics();
    assert_eq!((once.locate, once.group_reads), (1, 0));
    assert_eq!(kept.retained_bytes(), 0);
    let again = storage.read_kept(&mut kept, &ids(&rows), usize::MAX);
    assert_eq!(again.unwrap(), first.unwrap());
    let twice = storage.diagnostics();
    assert_eq!((twice.locate, twice.group_reads), (2, 0));
    assert_eq!(kept.retained_bytes(), 0);
}

#[test]
fn locators_of_chunks_whose_groups_stay_outlive_those_handed_out() {
    // More pages than the reader keeps locators of pass between two reads of
    // the chunks: each page's locator is spent once its bytes are handed out.
    let pages: Vec<_> = (0..READ_OBJECT_LIMIT as u64 + 500)
        .map(|n| {
            let canonical = encode_bytes_object(&n.to_be_bytes()).unwrap();
            FinalizedObject::new(ObjectRole::FileState, canonical).unwrap()
        })
        .collect();
    let page_ids: Vec<_> = pages.iter().map(FinalizedObject::id).collect();
    let memory = Arc::new(MemoryMetadata::default());
    let writer = Storage::new(memory.clone()).unwrap();
    save(&writer, pages);
    save(&writer, text_chunks(LOCATED_GROUP_OBJECTS));
    // One chunk of each group: a group read in part stays with the reader.
    let mut wanted = chunks(&memory);
    wanted.dedup_by_key(|row| (row.pack_id, row.group_number));
    let wanted = ids(&wanted);
    let storage = Storage::new(Arc::new(carrying(&memory))).unwrap();
    let mut kept = KeptReads::new();
    let mut read = |ids: &[ObjectId]| {
        let got = storage.read_kept(&mut kept, ids, usize::MAX).unwrap();
        assert!(ids
            .iter()
            .zip(&got)
            .all(|(id, bytes)| ObjectId::for_bytes(bytes) == *id));
        storage.diagnostics()
    };
    let mut before = read(&wanted);
    for demand in page_ids.chunks(64) {
        before = read(demand);
    }
    assert!(before.locator_evictions >= 500, "{before:?}");
    let after = read(&wanted);
    assert_eq!(after.locate, before.locate);
    assert_eq!(after.pack_read_bytes, before.pack_read_bytes);
}

#[test]
fn a_damaged_group_fails_as_it_fails_in_a_group_read() {
    let (memory, _, _) = history(LARGE, |m| m);
    let full: Vec<_> = (chunks(&memory).into_iter())
        .filter(|row| row.base.is_none())
        .collect();
    let first = full[0].pack_id;
    let rows: Vec<_> = full
        .into_iter()
        .filter(|row| row.pack_id == first)
        .collect();
    let wanted = ids(&rows);
    let intact = read(copy(&memory), &wanted, true).0.unwrap();
    let body = memory.state.lock().unwrap().packs[&first].body.clone();
    let header = layerfs_storage::pack::layout::parse_header(&body).unwrap();
    let mut caught = 0;
    for at in (header.body_offset..body.len()).step_by(4_093) {
        let carried = carrying(&memory);
        *carried.edit_lent.lock().unwrap() = Some(Box::new(move |lent| {
            let start = lent[0].1;
            lent[0].2[at - start] ^= 0x5a;
        }));
        let mut ranged = ChainProvider::new(copy(&memory));
        ranged.batched = true;
        *ranged.corrupt_range.lock().unwrap() = Some((first, at));
        let carried = mounted(Arc::new(carried), &wanted).0;
        let ranged = mounted(Arc::new(ranged), &wanted).0;
        assert_eq!(format!("{carried:?}"), format!("{ranged:?}"), "byte {at}");
        match carried {
            Ok(bytes) => assert_eq!(bytes, intact),
            Err(_) => caught += 1,
        }
    }
    assert!(caught > 0, "a used byte was damaged");
}

#[test]
fn a_chunk_s_row_of_another_role_is_answered_as_by_a_group_read() {
    let (memory, _, _) = history(LARGE, |m| m);
    let mut wanted = ids(&chunks(&memory));
    wanted.truncate(3);
    let mut refused = 0;
    for role in 1..=13 {
        let role = ObjectRole::from_code(role).unwrap();
        let wrong = copy(&memory);
        let mut state = wrong.state.lock().unwrap();
        state.objects.get_mut(&wanted[1]).unwrap().role = role;
        drop(state);
        let mut ranged = ChainProvider::new(copy(&wrong));
        ranged.batched = true;
        let carried = mounted(Arc::new(carrying(&wrong)), &wanted).0;
        let ranged = mounted(Arc::new(ranged), &wanted).0;
        assert_eq!(format!("{carried:?}"), format!("{ranged:?}"), "{role:?}");
        refused += usize::from(carried.is_err());
    }
    assert!((1..13).contains(&refused), "{refused} roles refused");
}

#[test]
fn a_reply_that_breaks_the_contract_is_refused() {
    let (memory, _, _) = history(LARGE, |m| m);
    let full: Vec<_> = (chunks(&memory).into_iter())
        .filter(|row| row.base.is_none())
        .collect();
    let first = full[0].pack_id;
    // A whole group of a pack of chunks that no row of the demand names.
    let foreign: Lent = {
        let pack = full.iter().map(|row| row.pack_id).find(|id| *id != first);
        let state = memory.state.lock().unwrap();
        let body = &state.packs[&pack.expect("a second pack")].body;
        let header = layout::parse_header(body).unwrap();
        let view = layout::directory_group_views(body, header).unwrap()[0];
        (
            pack.unwrap(),
            view.start,
            body[view.start..view.end].to_vec(),
        )
    };
    // One chunk alone, so that what is added stays within the reply's bound.
    let rows = &full[..1];
    let (beside, instead) = (foreign.clone(), foreign);
    let edits: [(&str, Edit); 6] = [
        ("shifted", Box::new(|lent| lent[0].1 += 1)),
        ("short", Box::new(|lent| lent[0].2.truncate(9))),
        ("twice", Box::new(|lent| lent.push(lent[0].clone()))),
        (
            "not located, beside its own",
            Box::new(move |lent| lent.push(beside.clone())),
        ),
        (
            "not located, instead",
            Box::new(move |lent| lent[0] = instead.clone()),
        ),
        (
            "too much",
            Box::new(|lent| lent[0].2.resize(LOCATED_GROUP_BYTES + 1, 0)),
        ),
    ];
    for (name, edit) in edits {
        let provider = carrying(&memory);
        *provider.edit_lent.lock().unwrap() = Some(edit);
        let got = mounted(Arc::new(provider), &ids(rows)).0;
        assert!(
            matches!(got, Err(StorageError::Integrity("located groups reply"))),
            "{name}: {got:?}"
        );
    }
}

#[test]
fn a_demand_over_its_budget_is_refused_as_before() {
    let (memory, _, _) = history(LARGE, |m| m);
    let rows = chunks(&memory);
    let total: usize = rows.iter().map(|row| row.canonical_length).sum();
    let refused = |provider: ChainProvider| {
        let storage = Storage::new(Arc::new(provider)).unwrap();
        let read = storage.read_kept(&mut KeptReads::new(), &ids(&rows), total - 1);
        (format!("{read:?}"), storage.diagnostics().group_reads)
    };
    let mut plain = ChainProvider::new(copy(&memory));
    plain.batched = true;
    let expected = refused(plain);
    assert!(expected.0.contains("read_canonical_bytes"), "{expected:?}");
    assert_eq!(refused(carrying(&memory)), expected);
    let storage = Storage::new(Arc::new(carrying(&memory))).unwrap();
    let repeated = [rows[0].object_id; 4];
    let bytes = rows[0].canonical_length * repeated.len();
    assert!(matches!(
        storage.read_kept(&mut KeptReads::new(), &repeated, bytes - 1),
        Err(StorageError::CapacityExceeded { actual, .. }) if actual == bytes as u64
    ));
    let got = storage
        .read_kept(&mut KeptReads::new(), &repeated, bytes)
        .unwrap();
    assert_eq!(got.len(), repeated.len());
}

#[test]
fn only_a_mount_s_reads_take_groups() {
    let (memory, _, _) = history(LARGE, |m| m);
    let wanted = ids(&chunks(&memory));
    let (got, work) = read(Arc::new(carrying(&memory)), &wanted, true);
    got.unwrap();
    assert_eq!(work.located_group_packs, 0);
    assert!(work.group_reads > 0);
}

#[test]
fn a_save_that_loses_its_chunks_locates_the_winners_together() {
    // Another writer publishes the same file first. The Save reads the
    // winners to compare them and goes on with the locators of that read: a
    // read that took the groups and kept no locator would locate every lost
    // chunk alone.
    let one_version = Shape {
        versions: 1,
        size: 1_100_000,
        ..LARGE
    };
    let locates = |carries: bool| {
        let opened: Arc<Mutex<Option<Arc<ChainProvider>>>> = Default::default();
        let wrap = |memory: Arc<MemoryMetadata>| -> Arc<dyn PackPersistence> {
            let mut provider = ChainProvider::new(memory);
            provider.batched = true;
            provider.carries = carries;
            let provider = Arc::new(provider);
            *opened.lock().unwrap() = Some(provider.clone());
            provider
        };
        let mut objects_saved = 0;
        let (_, _, work) = history_with(one_version, wrap, |storage, objects| {
            objects_saved = objects.len();
            let provider = opened.lock().unwrap().clone().unwrap();
            let (other, same) = (provider.inner.clone(), objects.clone());
            *provider.before_publish.lock().unwrap() = Some(Box::new(move || {
                save(&Storage::new(other).unwrap(), same);
            }));
            save(storage, objects);
        });
        assert!(objects_saved > 50, "{objects_saved} objects");
        assert_eq!(work.located_group_packs, 0);
        let provider = opened.lock().unwrap().clone().unwrap();
        let asked = provider.asked.lock().unwrap();
        let wide = asked.iter().any(|ids| ids.len() > 50);
        assert!(wide, "the winners were read in one demand");
        asked.len()
    };
    let expected = locates(false);
    assert!(expected < 10, "{expected} locates");
    assert_eq!(locates(true), expected);
}
