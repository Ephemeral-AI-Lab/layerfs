//! #1439: ancestor lists that are not the chain. The statement makes one when
//! a base and its child travel in one batch and another writer stores the
//! base first while the batch waits in its `INSERT`: the child's list is that
//! of the record that lost. No Save was seen to send both together, so these
//! batches are made by hand. A Save must not depend on it.
//!
//! A list longer than the chain refuses no Commit, and no Save makes a chain
//! past the cap on a list that is too short: it takes the places of a chain
//! from the rows. On a chain that is past the cap already a Save starts a new
//! one; `too_long.rs` has the longest and the heaviest of them.
use crate::chains::{decode, hinted, lists, row, url, Store};
use layerfs_content::{FinalizedConsumer, FinalizedObject, ObjectId};
use layerfs_storage::{
    location::PackDomain,
    pack::layout,
    policy::StoragePolicy,
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    Storage, StorageResult, WriteOutcome,
};
use std::{sync::Arc, time::Duration};

use crate::race_script::{cap_of, leaf_of, name_of, version_of};
use std::cell::Cell;
#[path = "base_lost.rs"]
mod base_lost;
#[path = "damage.rs"]
mod damage;
#[path = "too_long.rs"]
mod too_long;
/// The longest chain any policy allows.
const LONGEST: usize = 50;

/// How large the versions are.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Size {
    /// Pages cut so that a chain a little past the cap stays within the budgets.
    Cut,
    /// Pages as large as a tree makes them: a chain at the cap is over them.
    Full,
    /// So small that the longest chain any policy allows is within them.
    Small,
}
thread_local!(static SIZE: Cell<Size> = const { Cell::new(Size::Cut) });
fn sized(size: Size, test: impl FnOnce()) {
    SIZE.set(size);
    test();
    SIZE.set(Size::Cut);
}
thread_local!(static KIND: Cell<usize> = const { Cell::new(0) });
fn cap() -> usize {
    cap_of(KIND.get())
}
fn version(at: usize) -> FinalizedObject {
    page(KIND.get(), 77, at)
}
fn beside(at: usize) -> FinalizedObject {
    page(KIND.get(), 900 + at as u64, 0)
}

/// Version `at` of a page: what `version_of` makes of the other kinds, but with
/// the header of its role, which a Save asks for before it trusts a place.
fn page(kind: usize, tag: u64, at: usize) -> FinalizedObject {
    use layerfs_content::file::mapping::{encode_node, ChildDescriptor, ExtentNode, ExtentSlice};
    use layerfs_content::filesystem::tree::pages::format as sorted;
    use layerfs_content::object::{decode_bytes_object, encode_bytes_object};
    use layerfs_content::ObjectRole::*;
    let size = SIZE.get();
    let plain = version_of(kind, tag, at);
    let role = plain.role();
    let small = || {
        let mut bytes = crate::chains::noise(
            tag,
            if matches!(role, Chunk | WholeFile) {
                4_000
            } else {
                1_100
            },
        );
        bytes[100..108].copy_from_slice(&at.to_le_bytes());
        bytes
    };
    let entries = match size {
        Size::Cut => 100,
        Size::Full => 128,
        Size::Small => 20,
    };
    // One entry differs from the version before.
    let id = |entry: usize| {
        if size == Size::Small {
            let edit = if entry == 0 { at } else { 0 };
            return ObjectId::for_bytes(format!("{tag} {entry} {edit}").as_bytes());
        }
        let edit = (1..=at)
            .rev()
            .find(|edit| edit * 7 % entries == entry)
            .unwrap_or(0);
        ObjectId::for_bytes(format!("{tag} {entry} {edit}").as_bytes())
    };
    let with_header = |magic: [u8; 8], role: u8| {
        let mut value = match size {
            Size::Small => small(),
            _ => decode_bytes_object(plain.canonical()).unwrap().to_vec(),
        };
        if size == Size::Cut {
            value.truncate(4_000);
        }
        value[..8].copy_from_slice(&magic);
        value[10] = role;
        encode_bytes_object(&value).unwrap()
    };
    let canonical = match role {
        WholeFile if size == Size::Small => {
            layerfs_content::file::encode_whole_file_payload(&small()).unwrap()
        }
        Chunk if size == Size::Small => {
            layerfs_content::file::mapping::encode_chunk_object(&small()).unwrap()
        }
        InodeLeaf if size == Size::Small => {
            return leaf_of(tag, 12, |row| {
                format!("{tag} {row} {}", if row == 0 { at } else { 0 })
            })
        }
        DirectoryLeaf => with_header(sorted::DIRECTORY_MAGIC, sorted::DIRECTORY_LEAF_ROLE),
        DirectoryBranch => with_header(sorted::DIRECTORY_MAGIC, sorted::DIRECTORY_BRANCH_ROLE),
        InodeBranch => with_header(sorted::INODE_MAGIC, sorted::INODE_BRANCH_ROLE),
        ExtentLeaf => {
            let extents = (0..entries)
                .map(|entry| ExtentSlice::new(id(entry), 0, 4096).unwrap())
                .collect();
            let subtree_logical_bytes = entries as u64 * 4096;
            encode_node(
                &ExtentNode::Leaf {
                    subtree_logical_bytes,
                    extents,
                },
                true,
            )
            .unwrap()
        }
        ExtentBranch => {
            let child = |entry: usize| ChildDescriptor {
                cumulative_logical_end: (entry as u64 + 1) * 100 * 4096,
                cumulative_extent_end: (entry as u64 + 1) * 100,
                child_object_id: id(entry),
            };
            let children: Vec<_> = (0..entries).map(child).collect();
            let node = ExtentNode::Branch {
                level: 1,
                subtree_logical_bytes: entries as u64 * 100 * 4096,
                subtree_extent_count: entries as u64 * 100,
                children,
            };
            encode_node(&node, true).unwrap()
        }
        _ => return plain,
    };
    FinalizedObject::new(role, canonical).unwrap()
}
/// The base another writer stores first, and the child that is made on it.
const BASE: usize = 20;
const CHILD: usize = BASE + 1;

fn on_the_last(at: usize) -> FinalizedObject {
    hinted(version(at), &version(at - 1))
}

/// A Store whose pack ids start `ahead` later, where the base has `depth`
/// deltas below it. One more file shares its pack.
fn with_base(url: &str, tag: &str, ahead: usize, depth: usize) -> Store {
    let own = StoragePolicy::default();
    let (profile, small) = (own.format_profile(), own.small_file_threshold_bytes());
    let policy = match depth < cap() {
        // A larger threshold has larger budgets: by the default one no Save
        // builds a chain that is over them.
        true if KIND.get() == 1 => StoragePolicy::new(profile, 1 << 20, 16, 8),
        true => own,
        // An older record may lie deeper than any Save may put one now.
        false => StoragePolicy::new(profile, small, 50, 50).with_metadata_depth(50),
    };
    let store = Store::with_policy(url, tag, policy);
    let reserved = Reserve {
        packs: ahead,
        ordinals: ahead * 10,
    };
    store.handles.storage.reserve(reserved).unwrap();
    let storage = Storage::new(store.handles.storage.clone()).unwrap();
    // A chain longer than there are versions before the base begins with others.
    let more = depth.saturating_sub(BASE);
    let mut before = None;
    for at in (1_000..1_000 + more).chain(BASE - (depth - more)..=BASE) {
        let object = match &before {
            None => version(at),
            Some(before) => hinted(version(at), before),
        };
        before = Some(version(at));
        crate::chains::save(&storage, vec![object, beside(at)]);
    }
    store
}

/// The rows of `ids` in `store`, with their bases and their packs, as one
/// publication, which no Save sends.
fn together(store: &Store, ids: &[(ObjectId, Option<ObjectId>)]) -> Publication {
    let mut batch = Publication::default();
    let mut admin = store.admin();
    for (id, base) in ids {
        let mut location = row(store, *id).location;
        location.base = *base;
        batch.objects.push(location);
        let packed = |pack: &PublishedPack| pack.info().pack_id == location.pack_id;
        if !batch.packs.iter().any(packed) {
            let sql = "SELECT body FROM pack WHERE pack_id = $1";
            let body: Vec<u8> = admin.query_one(sql, &[&location.pack_id]).unwrap().get(0);
            let domain = PackDomain::for_lane(layout::parse_header(&body).unwrap().lane);
            let pack = PublishedPack::seal(location.pack_id, domain, Arc::new(body));
            batch.packs.push(pack);
        }
    }
    batch
}

/// A Store whose child has a list made on a base `ours` deltas deep, and a
/// chain through the other writer's record of that base, `theirs` deep.
fn a_list_of_another_chain(url: &str, tag: &str, ours: usize, theirs: usize) -> Store {
    let store = Store::with_policy(url, tag, StoragePolicy::default());
    let packs = 3_000;
    let reserved = Reserve {
        packs,
        ordinals: 60_000,
    };
    store.handles.storage.reserve(reserved).unwrap();
    let old = with_base(url, &format!("{tag}_old"), 1_000, ours);
    let other = with_base(url, &format!("{tag}_other"), 2_000, theirs);
    let base = version(BASE).id();
    // All that lies below the base was stored before.
    let below = format!(
        "INSERT INTO pack SELECT * FROM {0}.pack p WHERE NOT EXISTS (SELECT 1 \
         FROM {0}.object_location l WHERE l.pack_id = p.pack_id AND l.object_id = $1)",
        old.name
    );
    let mut admin = store.admin();
    let id = base.as_bytes().as_slice();
    admin.execute(&below, &[&id]).unwrap();
    let rows = format!(
        "INSERT INTO object_location SELECT * FROM {0}.object_location l \
         WHERE EXISTS (SELECT 1 FROM pack p WHERE p.pack_id = l.pack_id)",
        old.name
    );
    admin.execute(&rows, &[]).unwrap();
    let storage = Storage::new(old.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, vec![on_the_last(CHILD)]);
    let child = version(CHILD).id();
    let batch = together(
        &old,
        &[
            (base, (ours > 0).then(|| version(BASE - 1).id())),
            (beside(BASE).id(), None),
            (child, Some(base)),
        ],
    );
    for values in [&old.name, &other.name] {
        let copy =
            format!("INSERT INTO inode_value_block SELECT * FROM {values}.inode_value_block");
        admin.batch_execute(&copy).unwrap();
    }
    let mut winner = store.admin();
    let pid: i32 = winner
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    let hex: String = winner
        .query_one("SELECT encode($1, 'hex')", &[&id])
        .unwrap()
        .get(0);
    winner
        .batch_execute(&format!(
            "BEGIN; INSERT INTO pack SELECT * FROM {0}.pack; \
             INSERT INTO object_location SELECT * FROM {0}.object_location l \
             WHERE NOT EXISTS (SELECT 1 FROM {1}.object_location o WHERE o.object_id = l.object_id \
             AND o.object_id <> decode('{2}', 'hex'))",
            other.name, old.name, hex,
        ))
        .unwrap();
    let published = std::thread::scope(|scope| {
        let sent = scope.spawn(|| store.open().storage.publish(&batch));
        // Its statement looked for the base before the winner commits.
        let waits = "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))";
        let reached = (0..1_000).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            sent.is_finished() || admin.query_one(waits, &[&pid]).unwrap().get::<_, i64>(0) > 0
        });
        winner.batch_execute("COMMIT").unwrap();
        assert!(reached, "the batch did not wait for the other writer");
        sent.join().unwrap().unwrap()
    });
    assert!(published.lost.contains(&base), "the base was not lost");
    // The list of the record that lost, whatever this statement would store.
    let list = format!("UPDATE object_location SET ancestors = (SELECT ancestors FROM {}.object_location WHERE object_id = $1) WHERE object_id = $1", old.name);
    admin
        .execute(&list, &[&child.as_bytes().as_slice()])
        .unwrap();
    assert_eq!(lengths(&store, CHILD), (Some(ours + 1), theirs + 1));
    store
}

/// The entries of the stored list of version `at`, and of its chain.
fn lengths(store: &Store, at: usize) -> (Option<usize>, usize) {
    let id = version(at).id();
    let own = row(store, id).location.pack_id;
    let (stored, chain) = lists(store).remove(&id).unwrap();
    let stored = stored.map(|list| decode(own, &list).len());
    (stored, decode(own, &chain).len())
}

/// How deep a base has to lie, so that a chain with the child is over the byte
/// budgets.
fn heavy_below(kind: usize) -> usize {
    match kind {
        // Of 120 KiB: a reader charges a file's bases, here five, not the file.
        1 => 4,
        _ => cap_of(kind) - 1,
    }
}
/// The canonical bytes of the chain from the base down, by its rows.
fn weight(store: &Store) -> usize {
    let base = version(BASE).id();
    let own = row(store, base).location;
    let chain = lists(store).remove(&base).unwrap().1;
    let below = decode(own.pack_id, &chain).into_iter();
    own.canonical_length + below.map(|entry| entry.3).sum::<usize>()
}
/// The child is over the budgets, not nearly.
fn assert_too_heavy(store: &Store) {
    let (weight, limit) = match KIND.get() {
        1 => (weight(store), 512 << 10),
        _ => (weight(store) + version(CHILD).canonical().len(), 64 << 10),
    };
    println!("WEIGHT {} {weight} of {limit}", name_of(KIND.get()));
    assert!(weight > limit, "{weight} is within {limit}");
}

/// How a Save comes to the child: by its list alone, or knowing where the
/// base is stored, because it was given it before.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Knows {
    TheList,
    TheBase,
}

fn save(storage: &Storage, knows: Knows, at: usize, captured: bool) -> StorageResult<WriteOutcome> {
    let save = storage.begin_save()?;
    let mut objects = vec![on_the_last(at)];
    if knows == Knows::TheBase {
        objects.insert(0, version(BASE));
    }
    for object in objects {
        match captured {
            true => assert!(save.captured_sink().accept(object).is_ok()),
            false => save.accept(object).unwrap(),
        }
    }
    match captured {
        true => save.finish_prepared()?.publish_captured_overflow(),
        false => save.finish(),
    }
}

/// Each version from `first` reads back, by its list and without any.
fn read_back(store: &Store, first: usize, last: usize) {
    let read = |by: &str| {
        for at in first..=last {
            let fresh = Storage::new(store.open().storage.clone()).unwrap();
            let read = fresh.reader().unwrap().read_objects(&[version(at).id()]);
            let bytes = read.unwrap_or_else(|error| panic!("version {at} {by}: {error}"));
            assert!(bytes[0] == version(at).canonical(), "version {at} {by}");
        }
    };
    read("by its list");
    let sql = "UPDATE object_location SET ancestors = NULL";
    store.admin().batch_execute(sql).unwrap();
    read("without lists");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    Each,
    One,
}

/// What the Store says of the child's chain when the Saves begin.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shown {
    /// The list of the record that lost.
    AsLeft,
    /// No list.
    Null,
    /// The list of a whole record.
    Empty,
    /// The list as left, by which the handle read the child before it saves.
    ReadFirst,
}

/// Three versions after the child, by Saves on a handle each or on one: every
/// one is stored within the cap and reads back.
fn versions_on(kind: usize, lengths: [usize; 2], knows: Knows, captured: bool, handle: Handle) {
    versions_shown(kind, lengths, knows, captured, handle, Shown::AsLeft);
}
fn versions_shown(
    kind: usize,
    [ours, theirs]: [usize; 2],
    knows: Knows,
    captured: bool,
    handle: Handle,
    shown: Shown,
) {
    let Some(url) = url() else { return };
    KIND.set(kind);
    let size = SIZE.get();
    let tag = format!("sl_{kind}_{size:?}_{theirs}_{knows:?}_{captured}_{handle:?}_{shown:?}")
        .to_lowercase();
    let store = a_list_of_another_chain(&url, &tag, ours, theirs);
    if let Shown::Null | Shown::Empty = shown {
        let list: Option<&[u8]> = (shown == Shown::Empty).then_some(&[]);
        let sql = "UPDATE object_location SET ancestors = $1 WHERE object_id = $2";
        let child = version(CHILD).id();
        assert_eq!(
            store
                .admin()
                .execute(sql, &[&list, &child.as_bytes().as_slice()])
                .unwrap(),
            1
        );
    }
    // Nobody can read the child without its list.
    let past = theirs + 1 > cap() || SIZE.get() == Size::Full;
    if SIZE.get() == Size::Full {
        assert_too_heavy(&store);
    }
    let mut storage = Storage::new(store.open().storage.clone()).unwrap();
    println!(
        "CASE {tag} {} child {:?}",
        name_of(kind),
        lengths(&store, CHILD)
    );
    for at in CHILD + 1..=CHILD + 3 {
        if handle == Handle::Each {
            storage = Storage::new(store.open().storage.clone()).unwrap();
        }
        if shown == Shown::ReadFirst {
            let read = storage
                .reader()
                .unwrap()
                .read_objects(&[version(at - 1).id()])
                .unwrap();
            assert!(read[0] == version(at - 1).canonical());
        }
        save(&storage, knows, at, captured).unwrap_or_else(|error| panic!("version {at}: {error}"));
        let (list, chain) = lengths(&store, at);
        println!(
            "STORED {tag} v{at} list {list:?} chain {chain} cap {}",
            cap()
        );
        assert!(chain <= cap(), "version {at} has {chain} deltas below it");
        assert!(list.is_none_or(|list| list <= cap()), "a list past the cap");
    }
    if past {
        let mut out = Vec::new();
        let audit = store
            .handles
            .diagnose(Default::default(), &mut |seen| out.push(seen));
        for seen in out
            .iter()
            .filter(|seen| format!("{:?}", seen.outcome) != "Pass")
            .take(12)
        {
            println!("VERIFY {tag} {:?}", seen);
        }
        println!("VERIFY {tag} ended {audit:?}");
    }
    read_back(&store, if past { CHILD + 1 } else { CHILD }, CHILD + 3);
    if past {
        // It took the lists away. A file or a chunk may have been read by its
        // list until then, on the record that lost.
        let fresh = Storage::new(store.open().storage.clone()).unwrap();
        let read = fresh.reader().unwrap().read_objects(&[version(CHILD).id()]);
        let refused = read.expect_err("the child reads").to_string();
        println!("CHILD {tag} reads {refused}");
        let heavy = SIZE.get() == Size::Full;
        assert!(refused.contains(if heavy { "work" } else { "depth" }));
    }
}

/// A child whose own chain is `cap() + 3` long, with its true list or none:
/// what a race on a build before the fix could leave, each row stored alone.
fn on_a_chain_past_the_cap(kind: usize, listed: bool) {
    let Some(url) = url() else { return };
    KIND.set(kind);
    let store = past_the_cap(&url, &format!("sl_{kind}_past_{listed}"), listed);
    let storage = Storage::new(store.open().storage.clone()).unwrap();
    for at in CHILD + 1..=CHILD + 3 {
        save(&storage, Knows::TheList, at, at % 2 == 0)
            .unwrap_or_else(|error| panic!("version {at}: {error}"));
        assert!(lengths(&store, at).1 <= cap());
    }
    read_back(&store, CHILD + 1, CHILD + 3);
}
/// The Store of [`on_a_chain_past_the_cap`].
fn past_the_cap(url: &str, tag: &str, listed: bool) -> Store {
    let deep = with_base(url, &format!("{tag}_deep"), 0, cap() + 2);
    let storage = Storage::new(deep.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, vec![on_the_last(CHILD)]);
    let store = Store::with_policy(url, tag, StoragePolicy::default());
    store
        .handles
        .storage
        .reserve(Reserve {
            packs: 3_000,
            ordinals: 60_000,
        })
        .unwrap();
    let mut admin = store.admin();
    for table in ["pack", "object_location", "inode_value_block"] {
        admin
            .batch_execute(&format!(
                "INSERT INTO {table} SELECT * FROM {}.{table}",
                deep.name
            ))
            .unwrap();
    }
    if !listed {
        admin
            .batch_execute("UPDATE object_location SET ancestors = NULL")
            .unwrap();
    }
    assert_eq!(lengths(&store, CHILD).1, cap() + 3);
    store
}

/// The last check alone: selection's own checks are off, the choice is kept
/// across the landing of its base, and that base lost to a chain at the cap
/// whose lists are too short. The same Save made again is stored.
fn the_last_check_on_a_short_list(kind: usize) {
    use crate::unsettled_bases::{checks, kept, Race, Raced, UNREADABLE};
    let Some(url) = url() else { return };
    KIND.set(kind);
    let store = a_list_of_another_chain(&url, &format!("sl_{kind}_last"), 0, cap() - 2);
    let other = store.open();
    let race = Arc::new(Race::default());
    *race.before.lock().unwrap() = Some(Box::new(move || {
        KIND.set(kind);
        let theirs = Storage::new(other.storage.clone()).unwrap();
        crate::chains::save(&theirs, vec![on_the_last(CHILD + 1)]);
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race,
    }))
    .unwrap();
    let ended = std::cell::RefCell::new(None);
    let send = || {
        let save = mine.begin_save().unwrap();
        // The first one makes the Save look below the child.
        let beside = hinted(version(CHILD + 5), &version(CHILD));
        let mut objects = vec![beside, version(CHILD + 1)];
        // Enough of the kind to fill its packs, so that its record is sent.
        objects.extend((0..150).map(|nth| page(kind, 5_000 + nth, 0)));
        // The last one comes when the first wave is in flight.
        let noise =
            |seed: u64| crate::chains::whole(&crate::chains::noise(seed + 31, 128 * 1024 - 1));
        objects.extend((0..400).map(noise));
        objects.insert(310, on_the_last(CHILD + 2));
        let mut sink = save.captured_sink();
        let taken = objects
            .into_iter()
            .all(|object| sink.accept(object).is_ok());
        ended.replace(Some(match taken {
            true => save.finish().map(drop),
            false => Err(save.take_failure().unwrap()),
        }));
    };
    kept(|| {
        checks(&mine, false);
        send();
    });
    let first = ended.take().unwrap();
    println!(
        "LAST {} {:?} child+1 {:?}",
        name_of(kind),
        first.as_ref().map_err(|e| e.to_string()),
        lengths(&store, CHILD + 1)
    );
    assert_eq!(lengths(&store, CHILD + 1).1, cap(), "the other writer's");
    if first.is_ok() {
        println!(
            "LAST {} child+2 {:?}",
            name_of(kind),
            lengths(&store, CHILD + 2)
        );
    }
    let error = first.expect_err("a chain past the cap").to_string();
    assert!(error.contains(UNREADABLE), "{error}");
    // Still without selection's own checks: the other writer's chain is
    // stored now, and that is enough.
    send();
    ended.take().unwrap().expect("refused once more");
    assert!(lengths(&store, CHILD + 2).1 <= cap());
    read_back(&store, CHILD, CHILD + 2);
}
/// The statement compares where the Save read a delta's base with that base's
/// row, on both paths: elsewhere it stores nothing.
#[test]
fn a_base_measured_elsewhere_is_refused() {
    let Some(url) = url() else { return };
    KIND.set(0);
    for captured in [false, true] {
        let tag = format!("sl_place_{captured}");
        let made = with_base(&url, &format!("{tag}_made"), 1_000, 1);
        crate::chains::save(
            &Storage::new(made.handles.storage.clone()).unwrap(),
            vec![on_the_last(CHILD)],
        );
        let store = with_base(&url, &tag, 0, 1);
        store
            .handles
            .storage
            .reserve(Reserve {
                packs: 3_000,
                ordinals: 60_000,
            })
            .unwrap();
        let base = version(BASE).id();
        let mut batch = together(&made, &[(version(CHILD).id(), Some(base))]);
        let publish = |batch: &Publication| match captured {
            true => store.handles.storage.publish_captured(batch),
            false => store.handles.storage.publish(batch),
        };
        let count = "SELECT count(*) FROM object_location";
        let before = store.scalar(count);
        let place = |store: &Store| {
            let at = row(store, base).location;
            Some((at.pack_id, at.group_number, at.record_number))
        };
        batch.bases = vec![place(&made)];
        assert_ne!(place(&made), place(&store));
        let refused = publish(&batch).expect_err("the base is stored elsewhere");
        println!("PLACE captured {captured}: {refused:?}");
        assert!(format!("{refused:?}").contains("stored elsewhere than the Save read it"));
        assert_eq!(store.scalar(count), before);
        batch.bases = vec![place(&store)];
        assert!(publish(&batch).unwrap().lost.is_empty());
        assert_eq!(store.scalar(count), before + 1);
        read_back(&store, CHILD, CHILD);
    }
}

/// The depth a Save sends is held against the Store's own cap for the role,
/// whatever the lists say; nothing is stored past it.
fn a_count_past_the_cap(kind: usize, cap: u8) {
    let Some(url) = url() else { return };
    KIND.set(kind);
    for captured in [false, true] {
        let tag = format!("sl_count_{kind}_{captured}");
        let made = with_base(&url, &format!("{tag}_made"), 1_000, 1);
        let old = Storage::new(made.handles.storage.clone()).unwrap();
        crate::chains::save(&old, vec![on_the_last(CHILD)]);
        let store = with_base(&url, &tag, 0, 1);
        let storage = &store.handles.storage;
        storage
            .reserve(Reserve {
                packs: 3_000,
                ordinals: 60_000,
            })
            .unwrap();
        let base = version(BASE).id();
        let mut batch = together(&made, &[(version(CHILD).id(), Some(base))]);
        let before = store.scalar("SELECT count(*) FROM object_location");
        for (depth, stored) in [(cap + 1, 0), (cap, 1)] {
            batch.depths = vec![depth];
            let ended = match captured {
                true => storage.publish_captured(&batch),
                false => storage.publish(&batch),
            };
            println!("COUNT {depth} captured {captured}: {ended:?}");
            assert_eq!(ended.is_ok(), stored == 1);
            if let Err(error) = ended {
                assert!(format!("{error:?}").contains("past its depth cap"));
            }
            assert_eq!(
                store.scalar("SELECT count(*) FROM object_location"),
                before + stored
            );
        }
        // A leaf's record names the ordinals of the Store it was made in.
        if kind != 10 {
            read_back(&store, CHILD, CHILD);
        }
    }
}

/// No Save sends a base and its delta in one batch. The statement takes them
/// all the same: each gets the list of its chain, entry by entry.
#[test]
fn a_base_and_its_delta_in_one_batch_get_the_lists_of_their_chains() {
    let Some(url) = url() else { return };
    let kinds = [0, 2, 4, 9].into_iter();
    for (kind, captured) in kinds.flat_map(|kind| [(kind, false), (kind, true)]) {
        KIND.set(kind);
        let tag = format!("sl_both_{kind}_{captured}");
        let made = with_base(&url, &format!("{tag}_made"), 1_000, 2);
        let old = Storage::new(made.handles.storage.clone()).unwrap();
        crate::chains::save(&old, vec![on_the_last(CHILD)]);
        let store = Store::with_policy(&url, &tag, StoragePolicy::default());
        let storage = Storage::new(store.handles.storage.clone()).unwrap();
        crate::chains::save(&storage, vec![version(BASE - 2)]);
        crate::chains::save(&storage, vec![on_the_last(BASE - 1)]);
        let reserved = Reserve {
            packs: 3_000,
            ordinals: 60_000,
        };
        store.handles.storage.reserve(reserved).unwrap();
        let base = version(BASE).id();
        let batch = together(
            &made,
            &[
                (base, Some(version(BASE - 1).id())),
                (beside(BASE).id(), None),
                (version(CHILD).id(), Some(base)),
            ],
        );
        let sent = match captured {
            true => store.handles.storage.publish_captured(&batch),
            false => store.handles.storage.publish(&batch),
        };
        assert!(sent.unwrap().lost.is_empty());
        let mut lists = lists(&store);
        for (at, length) in [(BASE, 2), (CHILD, 3)] {
            assert_eq!(lengths(&store, at), (Some(length), length));
            let (stored, chain) = lists.remove(&version(at).id()).unwrap();
            assert_eq!(stored.unwrap(), chain, "version {at} of kind {kind}");
        }
        read_back(&store, BASE, CHILD);
    }
}

macro_rules! kinds { ($($name:ident: $kind:expr, $cap:expr;)*) => { $(mod $name {
    use super::*;
    const SHORT: [usize; 2] = [0, $cap - 2];
    const LONG: [usize; 2] = [$cap - 1, 0];
    #[test] fn a_short_list() { versions_on($kind, SHORT, Knows::TheList, false, Handle::Each); }
    #[test] fn a_short_list_captured() { versions_on($kind, SHORT, Knows::TheList, true, Handle::Each); }
    #[test] fn a_short_list_two_saves_on_one_handle() { versions_on($kind, SHORT, Knows::TheList, false, Handle::One); }
    #[test] fn a_short_list_whose_base_is_known() { versions_on($kind, SHORT, Knows::TheBase, false, Handle::Each); }
    #[test] fn a_long_list() { versions_on($kind, LONG, Knows::TheList, false, Handle::Each); }
    #[test] fn a_long_list_captured() { versions_on($kind, LONG, Knows::TheBase, true, Handle::Each); }
    #[test] fn past_the_cap_already_with_a_short_list() { versions_on($kind, [0, $cap + 2], Knows::TheList, false, Handle::Each); }
    #[test] fn past_the_cap_already_with_its_whole_list() { on_a_chain_past_the_cap($kind, true); }
    #[test] fn past_the_cap_already_with_no_list() { on_a_chain_past_the_cap($kind, false); }
    #[test] fn a_count_past_the_cap_is_refused() { a_count_past_the_cap($kind, $cap); }
    #[test] fn the_last_check_alone_on_a_short_list() { the_last_check_on_a_short_list($kind); }
})* } }
macro_rules! shown { ($($name:ident: $kind:expr, $cap:expr;)*) => { $(mod $name {
    use super::*;
    fn on(handle: Handle, shown: Shown) { versions_shown($kind, [0, $cap - 2], Knows::TheList, false, handle, shown); }
    #[test] fn no_list() { on(Handle::Each, Shown::Null); }
    #[test] fn no_list_on_one_handle() { on(Handle::One, Shown::Null); }
    #[test] fn the_list_of_a_whole_record() { on(Handle::Each, Shown::Empty); }
    #[test] fn the_list_of_a_whole_record_on_one_handle() { on(Handle::One, Shown::Empty); }
    #[test] fn a_short_list_read_first() { on(Handle::Each, Shown::ReadFirst); }
    #[test] fn a_short_list_read_first_on_one_handle() { on(Handle::One, Shown::ReadFirst); }
})* } }
shown! { shown_file: 0, 16; shown_chunk: 2, 8; shown_directory_leaf: 4, 8; shown_inode_branch: 9, 8; }
kinds! { file: 0, 16; chunk: 2, 8; directory_leaf: 4, 8; directory_branch: 6, 8; extent_leaf: 7, 8; extent_branch: 8, 8; inode_branch: 9, 8; }
/// A leaf that lies on other ordinals than it was made on is not readable at
/// all, so only a long list can be tried on one.
#[test]
fn inode_leaf_a_long_list() {
    KIND.set(10);
    versions_on(10, [7, 0], Knows::TheList, false, Handle::Each);
}
#[test]
fn inode_leaf_a_count_past_the_cap_is_refused() {
    a_count_past_the_cap(10, 8);
}
#[test]
fn inode_leaf_past_the_cap_already_with_its_whole_list() {
    on_a_chain_past_the_cap(10, true);
}
#[test]
fn inode_leaf_past_the_cap_already_with_no_list() {
    on_a_chain_past_the_cap(10, false);
}
