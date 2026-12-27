//! Reading on in a pack: a demand that goes on where the groups a reader holds
//! of a pack end reads the rest of the pack with it. Files read in the order
//! they were saved in cost two reads a pack; a file read alone costs its own
//! group; and no group nobody asked for can fail a demand.
use crate::{chains, locator_pressure::support, metadata::MemoryMetadata};
use chains::{copy, history_with, ChainProvider, Shape};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    location::ObjectLocation, pack::layout, port::PersistenceError, KeptReads, Storage,
    StorageResult,
};
use std::{collections::BTreeMap, sync::Arc};

/// 900 files of 1 KiB, saved, in the order they were saved in.
fn files() -> (Arc<MemoryMetadata>, Vec<FinalizedObject>) {
    let memory = Arc::new(MemoryMetadata::default());
    let writer = Storage::new(memory.clone()).unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let files: Vec<_> = (0..900)
        .map(|_| {
            let bytes: Vec<u8> = (0..1_024)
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
fn places(memory: &MemoryMetadata, files: &[FinalizedObject]) -> Vec<ObjectLocation> {
    let state = memory.state.lock().unwrap();
    files.iter().map(|file| state.objects[&file.id()]).collect()
}
/// A mount's reader that knows where every file lies, and its provider.
fn reader(
    memory: &Arc<MemoryMetadata>,
    files: &[FinalizedObject],
) -> (Arc<ChainProvider>, Storage) {
    let mut provider = ChainProvider::new(memory.clone());
    provider.batched = true;
    let provider = Arc::new(provider);
    let storage = Storage::new(provider.clone()).unwrap();
    let ids: Vec<ObjectId> = files.iter().map(FinalizedObject::id).collect();
    storage.lengths_kept(&mut KeptReads::new(), &ids).unwrap();
    (provider, storage)
}
/// Where each group of a pack lies.
fn views(memory: &MemoryMetadata, pack: i64) -> Vec<layout::GroupView> {
    let state = memory.state.lock().unwrap();
    let pack = &state.packs[&pack];
    // A pack that was cut still has its directory.
    let mut body = pack.body.as_ref().clone();
    body.resize(pack.info.length, 0);
    layout::directory_group_views(&body, layout::parse_header(&body).unwrap()).unwrap()
}
/// The groups each read asked for: `(pack, first group, last group)`.
fn asked(provider: &ChainProvider, memory: &MemoryMetadata) -> Vec<(i64, usize, usize)> {
    let mut out = Vec::new();
    for read in provider.requests.lock().unwrap().iter().flatten() {
        let views = views(memory, read.pack.pack_id);
        let [range] = &read.ranges[..] else {
            panic!("one run of groups: {:?}", read.ranges)
        };
        let first = views.iter().position(|view| view.start == range.offset);
        let last = views
            .iter()
            .position(|view| view.end == range.offset + range.length);
        out.push((read.pack.pack_id, first.unwrap(), last.unwrap()));
    }
    out
}

#[test]
fn files_read_in_the_order_saved_cost_two_reads_a_pack() {
    let (memory, files) = files();
    let rows = places(&memory, &files);
    let mut groups = BTreeMap::new();
    for row in &rows {
        let last = groups.entry(row.pack_id).or_insert(0);
        *last = row.group_number.max(*last);
    }
    assert!(
        groups.len() > 2 && groups.values().all(|last| *last > 1),
        "{groups:?}"
    );
    let (provider, storage) = reader(&memory, &files);
    let mut kept = KeptReads::new();
    for file in &files {
        let read = storage.read_kept(&mut kept, &[file.id()], usize::MAX);
        assert_eq!(read.unwrap()[0], file.canonical());
    }
    let expected: Vec<_> = (groups.iter())
        .flat_map(|(pack, last)| [(*pack, 0, 0), (*pack, 1, *last)])
        .collect();
    assert_eq!(asked(&provider, &memory), expected);
}

#[test]
fn a_file_read_alone_costs_its_own_group() {
    let (memory, files) = files();
    let rows = places(&memory, &files);
    let (provider, storage) = reader(&memory, &files);
    let mut kept = KeptReads::new();
    let mut expected = Vec::new();
    // The last file of each group, groups from the last to the first.
    for at in (0..files.len()).rev() {
        let (pack, group) = (rows[at].pack_id, rows[at].group_number);
        if expected.last() == Some(&(pack, group, group)) {
            continue;
        }
        let read = storage.read_kept(&mut kept, &[files[at].id()], usize::MAX);
        assert_eq!(read.unwrap()[0], files[at].canonical());
        expected.push((pack, group, group));
    }
    assert_eq!(asked(&provider, &memory), expected);
}

/// A demand with one result for all its objects, and one with a result each.
type Read = fn(&Storage, &mut KeptReads, &[ObjectId]) -> StorageResult<Vec<StorageResult<Vec<u8>>>>;
const BOTH: [Read; 2] = [
    |storage, kept, ids| {
        let read = storage.read_kept(kept, ids, usize::MAX)?;
        Ok(read.into_iter().map(Ok).collect())
    },
    |storage, kept, ids| storage.read_each_kept(kept, ids),
];
/// Reads every file alone in the order saved; the groups of those that fail,
/// each with how many of its files did.
fn failing(
    read: Read,
    storage: &Storage,
    files: &[FinalizedObject],
    rows: &[ObjectLocation],
) -> BTreeMap<(i64, usize), usize> {
    let (mut kept, mut failed) = (KeptReads::new(), BTreeMap::new());
    for (row, file) in rows.iter().zip(files) {
        match read(storage, &mut kept, &[file.id()]).and_then(|mut read| read.remove(0)) {
            Ok(bytes) => assert_eq!(bytes, file.canonical()),
            Err(_) => *failed.entry((row.pack_id, row.group_number)).or_insert(0) += 1,
        }
    }
    failed
}
/// The first pack and its last group.
fn first_pack(rows: &[ObjectLocation]) -> (i64, usize) {
    let own = rows.iter().filter(|row| row.pack_id == rows[0].pack_id);
    let last = own.map(|row| row.group_number).max().unwrap();
    assert!(last > 2, "a pack of several groups");
    (rows[0].pack_id, last)
}

#[test]
fn a_damaged_group_fails_its_own_files_and_no_other() {
    for read in BOTH {
        for damaged in [0, 2] {
            let (memory, files) = files();
            let rows = places(&memory, &files);
            let (pack, _) = first_pack(&rows);
            let view = views(&memory, pack)[damaged];
            let (provider, storage) = reader(&memory, &files);
            *provider.corrupt_range.lock().unwrap() = Some((pack, (view.start + view.end) / 2));
            let failed = failing(read, &storage, &files, &rows);
            assert!(failed.keys().eq([&(pack, damaged)]), "{failed:?}");
        }
    }
}

/// The Store lost the end of `pack`: `length` bytes of it are left.
fn cut(memory: &MemoryMetadata, pack: i64, length: usize) {
    let mut state = memory.state.lock().unwrap();
    Arc::make_mut(&mut state.packs.get_mut(&pack).unwrap().body).truncate(length);
}

/// The Store lost the first pack's last byte: of what a read asks for that
/// reaches the pack's end, the groups that came whole are held, and only the
/// files of the last one fail. No group is asked for twice.
#[test]
fn a_cut_group_that_was_only_read_on_fails_no_other_file() {
    let (memory, files) = files();
    let rows = places(&memory, &files);
    let (pack, last) = first_pack(&rows);
    let (provider, storage) = reader(&memory, &files);
    cut(&memory, pack, views(&memory, pack)[last].end - 1);
    let own = |row: &&ObjectLocation| (row.pack_id, row.group_number) == (pack, last);
    let own = rows.iter().filter(own).count();
    let failed = failing(BOTH[0], &storage, &files, &rows);
    assert_eq!(failed, BTreeMap::from([((pack, last), own)]));
    let mut expected = vec![(pack, 0, 0), (pack, 1, last)];
    expected.extend(vec![(pack, last, last); own]);
    assert_eq!(asked(&provider, &memory)[..expected.len()], expected);
}

/// Wherever a pack is cut, a read that asks for the rest of it too fails when
/// one that asks for the wanted groups alone does, with the same error and in
/// one call; and afterwards the reader holds the groups that came whole.
#[test]
fn a_longer_read_of_a_cut_pack_answers_as_one_of_the_wanted_groups_alone() {
    let (memory, files) = files();
    let rows = places(&memory, &files);
    let (pack, last) = first_pack(&rows);
    let views = views(&memory, pack);
    let of = |group: usize| {
        let row = |row: &ObjectLocation| (row.pack_id, row.group_number) == (pack, group);
        files[rows.iter().position(row).unwrap()].id()
    };
    let mut demands: Vec<Vec<usize>> = (1..=last).map(|group| vec![group]).collect();
    demands.extend([vec![1, last], vec![1, 3], vec![2, 3, last]]);
    let mut lengths = vec![views[0].start, views[0].start + 1];
    lengths.extend((views[1..=last].iter()).flat_map(|view| [view.start, view.end - 1]));
    let mut outcomes = [0; 2];
    for read in BOTH {
        for (length, wanted) in
            (lengths.iter()).flat_map(|at| demands.iter().map(move |w| (*at, w)))
        {
            let cut_to = |on: bool| {
                let memory = copy(&memory);
                let (provider, storage) = reader(&memory, &files);
                let mut kept = KeptReads::new();
                if on {
                    let before = read(&storage, &mut kept, &[of(wanted[0] - 1)]).unwrap();
                    assert!(before[0].is_ok());
                }
                cut(&memory, pack, length);
                provider.requests.lock().unwrap().clear();
                let ids: Vec<_> = wanted.iter().map(|group| of(*group)).collect();
                let got = format!("{:?}", read(&storage, &mut kept, &ids));
                assert_eq!(provider.requests.lock().unwrap().len(), 1, "one call");
                (memory, provider, storage, kept, got)
            };
            let (_, _, _, _, alone) = cut_to(false);
            let (memory, provider, storage, mut kept, on) = cut_to(true);
            assert_eq!(on, alone, "{wanted:?} of a pack cut to {length}");
            let failed = on.contains("Malformed");
            outcomes[usize::from(failed)] += 1;
            if failed {
                continue;
            }
            let longer = asked_groups(&provider, &memory);
            assert_eq!(longer, (wanted[0]..=last).collect::<Vec<_>>());
            provider.requests.lock().unwrap().clear();
            let held: Vec<_> = (wanted[0]..=last)
                .filter(|group| {
                    read(&storage, &mut kept, &[of(*group)]).is_ok_and(|got| got[0].is_ok())
                })
                .collect();
            let whole = |group: &usize| views[*group].end <= length;
            let expected: Vec<_> = (wanted[0]..=last).filter(whole).collect();
            assert_eq!(held, expected, "{wanted:?} of a pack cut to {length}");
            let again = asked_groups(&provider, &memory);
            assert!(again.iter().all(|group| !whole(group)), "{again:?}");
        }
    }
    assert!(outcomes.iter().all(|count| *count > 10), "{outcomes:?}");
}
/// The groups that the ranges asked for so far cover, in order.
fn asked_groups(provider: &ChainProvider, memory: &MemoryMetadata) -> Vec<usize> {
    let mut out = Vec::new();
    for read in provider.requests.lock().unwrap().iter().flatten() {
        let views = views(memory, read.pack.pack_id);
        for range in &read.ranges {
            let end = range.offset + range.length;
            let inside = |view: &layout::GroupView| range.offset <= view.start && view.end <= end;
            out.extend((0..views.len()).filter(|group| inside(&views[*group])));
        }
    }
    out
}

/// A reader that holds the first group of the first two packs, the files of
/// the group after it in each, and what reads that take these ask for.
#[allow(clippy::type_complexity)]
fn at_the_second_groups() -> (
    Arc<MemoryMetadata>,
    Arc<ChainProvider>,
    Storage,
    KeptReads,
    Vec<FinalizedObject>,
    [(i64, usize); 2],
) {
    let (memory, files) = files();
    let rows = places(&memory, &files);
    let (first, last) = first_pack(&rows);
    let rest = rows.iter().position(|row| row.pack_id != first).unwrap();
    let (second, end) = first_pack(&rows[rest..]);
    let (provider, storage) = reader(&memory, &files);
    let (mut kept, mut wanted) = (KeptReads::new(), Vec::new());
    for (row, file) in rows.iter().zip(&files) {
        match row.group_number {
            0 if row.pack_id == first || row.pack_id == second => {
                storage
                    .read_kept(&mut kept, &[file.id()], usize::MAX)
                    .unwrap();
            }
            1 if row.pack_id == first || row.pack_id == second => wanted.push(file.clone()),
            _ => {}
        }
    }
    provider.requests.lock().unwrap().clear();
    let packs = [(first, last), (second, end)];
    (memory, provider, storage, kept, wanted, packs)
}

/// Two packs in one call, and the second is cut: with one result for all, what
/// was wanted came whole and is handed out. With a result each the call asks
/// for the packs' lengths too, and the cut one fails its files, as it does in a
/// read that asks for no more.
#[test]
fn a_cut_pack_in_a_longer_read_fails_no_other_pack() {
    for (read, each) in BOTH.into_iter().zip([false, true]) {
        let (memory, provider, storage, mut kept, files, packs) = at_the_second_groups();
        let [(first, last), (second, end)] = packs;
        cut(&memory, second, views(&memory, second)[end].end - 1);
        let ids: Vec<_> = files.iter().map(FinalizedObject::id).collect();
        let got = read(&storage, &mut kept, &ids).unwrap();
        let lost = {
            let state = memory.state.lock().unwrap();
            let lost = |id: &ObjectId| each && state.objects[id].pack_id == second;
            ids.iter().map(lost).collect::<Vec<_>>()
        };
        assert_eq!(lost.contains(&true), each);
        for ((file, got), lost) in files.iter().zip(got).zip(lost) {
            assert_eq!(got.ok().as_deref(), (!lost).then_some(file.canonical()));
        }
        assert_eq!(
            asked(&provider, &memory),
            [(first, 1, last), (second, 1, end)]
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }
}

/// A page that reads on in a pack that was cut and also goes by a list that is
/// wrong: the list is found stale, counted and forgotten as in a page that
/// reads nothing on, with the same answer and in as many calls.
#[test]
fn a_cut_pack_hides_no_stale_hint() {
    let shape = Shape {
        files: 1,
        versions: 3,
        size: 6_000,
        rewrite: false,
        reopen: None,
    };
    let (_, small) = files();
    let save = |storage: &Storage, objects: Vec<FinalizedObject>| {
        let save = storage.begin_save().unwrap();
        (objects.into_iter()).for_each(|object| save.accept(object).unwrap());
        save.finish().unwrap();
    };
    let last = |storage: &Storage, objects| {
        save(storage, objects);
        save(storage, small.clone());
    };
    let (memory, deltas, _) = history_with(shape, |memory| memory, last);
    let rows = places(&memory, &small);
    let (pack, last) = first_pack(&rows);
    let second = rows.iter().position(|row| row.group_number == 1).unwrap();
    let ids = [small[second].id(), deltas[0]];
    // The list names a pack that is not stored, or a group that its pack has
    // not, which the walk meets, or without a directory the page itself.
    for (wrong, read) in (0..3).flat_map(|wrong| BOTH.map(|read| (wrong, read))) {
        let [alone, on] = [false, true].map(|on| {
            let memory = copy(&memory);
            let mut provider = ChainProvider::new(memory.clone());
            provider.batched = true;
            *provider.edit.lock().unwrap() = Some(Box::new(move |answer| {
                for member in answer.chains.iter_mut().flat_map(|c| &mut c.members) {
                    match wrong {
                        0 => member.pack.pack_id += 1_000_000,
                        _ => member.group_number += 40,
                    }
                }
                let kept = |id: i64| wrong != 2 || id == pack;
                answer.directories.retain(|of| kept(of.pack.pack_id));
            }));
            let provider = Arc::new(provider);
            let storage = Storage::new(provider.clone()).unwrap();
            let mut kept = KeptReads::new();
            if on {
                read(&storage, &mut kept, &[small[0].id()]).unwrap();
            }
            storage.lengths_kept(&mut kept, &ids).unwrap();
            cut(&memory, pack, views(&memory, pack)[last].end - 1);
            provider.requests.lock().unwrap().clear();
            let got = format!("{:?}", read(&storage, &mut kept, &ids));
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests[0].iter().any(|read| read.short), on);
            let stale = storage.diagnostics().chain_hint_stale;
            assert_eq!(stale, 1, "{wrong}: {got}");
            (requests.len(), got)
        });
        assert_eq!(on, alone, "{wrong}");
    }
}

#[test]
fn a_call_that_fails_is_the_demands_failure_at_once() {
    let refused = |status: &str| PersistenceError::Refused {
        status: status.to_owned(),
    };
    for error in [
        PersistenceError::Missing,
        PersistenceError::Malformed,
        PersistenceError::Uncertain,
        PersistenceError::Busy,
        PersistenceError::BackendUnavailable,
        refused("Cancelled"),
        refused("Capacity"),
    ] {
        // The whole call, or the one pack it asks for.
        for (read, pack) in (BOTH.into_iter()).flat_map(|read| [(read, false), (read, true)]) {
            let (memory, provider, storage, mut kept, files, packs) = at_the_second_groups();
            let [(first, last), _] = packs;
            match pack {
                false => *provider.fail_read.lock().unwrap() = Some(error.clone()),
                true => *provider.fail_pack.lock().unwrap() = Some((first, error.clone())),
            }
            let failed = read(&storage, &mut kept, &[files[0].id()])
                .and_then(|mut read| read.remove(0))
                .unwrap_err();
            assert!(
                format!("{failed:?}").contains(&format!("{error:?}")),
                "{failed:?}"
            );
            assert_eq!(asked(&provider, &memory), [(first, 1, last)]);
        }
    }
}
