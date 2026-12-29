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
//!
//! A chain is one Save for each version, and a Store costs as much as twenty of
//! them, so the kinds of a test have their chains in one Store, made once, and
//! its cases start from a copy of its rows ([`Made`]).
use crate::chains::{decode, drop_schema, empty, hinted, lists_of, row, row_by, url, Store};
use layerfs_content::{FinalizedConsumer, FinalizedObject, ObjectId};
use layerfs_persistence::diagnostic::Outcome;
use layerfs_storage::{
    location::PackDomain,
    pack::layout,
    policy::StoragePolicy,
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    Storage, StorageResult, WriteOutcome,
};
use std::{sync::Arc, time::Duration};

use crate::race_script::{cap_of, leaf_of, name_of, version_of};
use crate::unsettled_bases::{checks, kept, unlike, unlike_files, Race, Raced, LATER};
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

/// A file, a chunk, a directory leaf, an extent leaf and an inode branch. A
/// directory branch goes the way of a directory leaf and an extent branch that
/// of an extent leaf: `layerfs-storage` names both or neither wherever it asks
/// for a role. Only the statement has each by its number ([`EVERY`]).
const KINDS: [usize; 5] = [0, 2, 4, 7, 9];
/// The same and a lone inode leaf, which has a walk of its own.
const WITH_LEAF: [usize; 6] = [0, 2, 4, 7, 9, 10];
/// Every role that is stored as a delta.
const EVERY: [usize; 8] = [0, 2, 4, 6, 7, 8, 9, 10];

/// Those that can be over the byte budgets within the cap: a chunk is at most
/// 32 KiB, so eight bases are 256 of 512 KiB, and a mapping page has at most 128
/// entries, so that nine of them are within 64 KiB.
const HEAVY: [usize; 4] = [1, 5, 9, 11];

/// `run` for each of `kinds`, which is [`KIND`] meanwhile.
fn each<T>(kinds: &[usize], mut run: impl FnMut(usize) -> T) -> Vec<T> {
    let run = |&kind: &usize| {
        KIND.set(kind);
        run(kind)
    };
    kinds.iter().map(run).collect()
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
/// Pack ids and ordinals past all that the Stores its rows come from have.
const PAST_THEIRS: Reserve = Reserve {
    packs: 3_000,
    ordinals: 60_000,
};
/// A Store under the default policy, with none of the pack ids below.
fn new_store(url: &str, tag: &str) -> Store {
    let store = Store::with_policy(url, tag, StoragePolicy::default());
    store.handles.storage.reserve(PAST_THEIRS).unwrap();
    store
}
const TABLES: [&str; 3] = ["pack", "inode_value_block", "object_location"];
/// Adds the rows of the Store or copy `from`.
fn add_rows(admin: &mut postgres::Client, from: &str) {
    let copy = |table| format!("INSERT INTO {table} SELECT * FROM {from}.{table};");
    admin.batch_execute(&TABLES.map(copy).concat()).unwrap();
}

/// A Store and a copy of its rows as they were made, for its next case.
struct Made {
    store: Store,
    copy: String,
}
impl Made {
    fn new(store: Store) -> Self {
        let copy = format!("{}_copy", store.name);
        drop_schema(&store.url, &copy);
        let keep = |table| format!("CREATE TABLE {copy}.{table} AS TABLE {table};");
        let sql = format!("CREATE SCHEMA {copy};{}", TABLES.map(keep).concat());
        store.observe().batch_execute(&sql).unwrap();
        Self { store, copy }
    }
    /// The Store with its first rows and no others. A case opens a session of
    /// its own, which knows nothing of the case before.
    fn again(&self) -> &Store {
        let mut admin = self.store.observe();
        empty(&mut admin);
        add_rows(&mut admin, &self.copy);
        drop(admin);
        self.store.handles.storage.reserve(PAST_THEIRS).unwrap();
        &self.store
    }
}
impl Drop for Made {
    fn drop(&mut self) {
        drop_schema(&self.store.url, &self.copy);
    }
}

/// A Store whose pack ids start `ahead` later, where the base of each of
/// `kinds` has `depth` deltas below it. One more object of the kind shares its
/// pack.
fn with_base(
    url: &str,
    tag: &str,
    ahead: usize,
    kinds: &[usize],
    depth: impl Fn() -> usize,
) -> Store {
    let own = StoragePolicy::default();
    let (profile, small) = (own.format_profile(), own.small_file_threshold_bytes());
    let within = each(kinds, |_| depth() < cap()).into_iter().all(|yes| yes);
    let policy = match within {
        // A larger threshold has larger budgets: by the default one no Save
        // builds a chain that is over them.
        true if kinds.contains(&1) => StoragePolicy::new(profile, 1 << 20, 16, 8),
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
    // The versions of each chain. One that is longer than there are versions
    // before the base begins with others.
    let chains = each(kinds, |_| {
        let depth = depth();
        let more = depth.saturating_sub(BASE);
        let versions = (1_000..1_000 + more).chain(BASE - (depth - more)..=BASE);
        versions.collect::<Vec<_>>()
    });
    // One Save for a version of each; all come to the base in the last one.
    let last = chains.iter().map(Vec::len).max().unwrap();
    for level in 0..last {
        let mut objects = Vec::new();
        for (&kind, chain) in kinds.iter().zip(&chains) {
            KIND.set(kind);
            let Some(nth) = (level + chain.len()).checked_sub(last) else {
                continue;
            };
            let object = version(chain[nth]);
            objects.push(match nth {
                0 => object,
                _ => hinted(object, &version(chain[nth - 1])),
            });
            objects.push(beside(chain[nth]));
        }
        crate::chains::save(&storage, objects);
    }
    store
}

/// The rows of `ids` in `store`, with their bases and their packs, as one
/// publication, which no Save sends.
fn together(store: &Store, ids: &[(ObjectId, Option<ObjectId>)]) -> Publication {
    let mut batch = Publication::default();
    let mut admin = store.observe();
    for (id, base) in ids {
        let mut location = row_by(&mut admin, *id).location;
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

/// A Store where the child of each of `kinds` has a list made on a base
/// `lengths()[0]` deltas deep, and a chain through the other writer's record of
/// that base, `lengths()[1]` deep.
fn a_list_of_another_chain(
    url: &str,
    tag: &str,
    kinds: &[usize],
    lengths: impl Fn() -> [usize; 2],
) -> Store {
    let store = new_store(url, tag);
    let old = with_base(url, &format!("{tag}_old"), 1_000, kinds, || lengths()[0]);
    let other = with_base(url, &format!("{tag}_other"), 2_000, kinds, || lengths()[1]);
    let bases = each(kinds, |_| version(BASE).id());
    let ids: Vec<&[u8]> = bases.iter().map(|id| id.as_bytes().as_slice()).collect();
    // All that lies below the bases was stored before: no pack of the last Save.
    let last = each(kinds, |_| [version(BASE).id(), beside(BASE).id()]).concat();
    let last: Vec<&[u8]> = last.iter().map(|id| id.as_bytes().as_slice()).collect();
    let below = format!(
        "INSERT INTO pack SELECT * FROM {0}.pack p WHERE NOT EXISTS (SELECT 1 \
         FROM {0}.object_location l WHERE l.pack_id = p.pack_id AND l.object_id = ANY($1))",
        old.name
    );
    let mut admin = store.admin();
    admin.execute(&below, &[&last]).unwrap();
    let rows = format!(
        "INSERT INTO object_location SELECT * FROM {0}.object_location l \
         WHERE EXISTS (SELECT 1 FROM pack p WHERE p.pack_id = l.pack_id)",
        old.name
    );
    admin.execute(&rows, &[]).unwrap();
    let storage = Storage::new(old.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, each(kinds, |_| on_the_last(CHILD)));
    let batch = each(kinds, |_| {
        let base = version(BASE).id();
        [
            (base, (lengths()[0] > 0).then(|| version(BASE - 1).id())),
            (beside(BASE).id(), None),
            (version(CHILD).id(), Some(base)),
        ]
    });
    let batch = together(&old, &batch.concat());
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
    let packs = format!("BEGIN; INSERT INTO pack SELECT * FROM {}.pack", other.name);
    winner.batch_execute(&packs).unwrap();
    let theirs = format!(
        "INSERT INTO object_location SELECT * FROM {0}.object_location l \
         WHERE NOT EXISTS (SELECT 1 FROM {1}.object_location o WHERE o.object_id = l.object_id \
         AND o.object_id <> ALL($1))",
        other.name, old.name,
    );
    winner.execute(&theirs, &[&ids]).unwrap();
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
    let lost = |id| published.lost.contains(id);
    assert!(bases.iter().all(lost), "a base was not lost");
    // The list of the record that lost, whatever this statement would store.
    let list = format!(
        "UPDATE object_location l SET ancestors = o.ancestors FROM {}.object_location o \
         WHERE o.object_id = l.object_id AND l.object_id = ANY($1)",
        old.name
    );
    let children = each(kinds, |_| version(CHILD).id());
    let children: Vec<&[u8]> = children.iter().map(|id| id.as_bytes().as_slice()).collect();
    admin.execute(&list, &[&children]).unwrap();
    each(kinds, |_| {
        let [ours, theirs] = lengths();
        assert_eq!(self::lengths(&store, CHILD), (Some(ours + 1), theirs + 1));
    });
    store
}

/// The entries of the stored list of version `at`, and of its chain.
fn lengths(store: &Store, at: usize) -> (Option<usize>, usize) {
    lengths_of(store, version(at).id())
}
fn lengths_of(store: &Store, id: ObjectId) -> (Option<usize>, usize) {
    let own = row(store, id).location.pack_id;
    let (stored, chain) = lists_of(store, &[id]).remove(&id).unwrap();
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
    let chain = lists_of(store, &[base]).remove(&base).unwrap().1;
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

/// A new handle on a session of its own.
fn fresh(store: &Store) -> Storage {
    Storage::new(store.open().storage.clone()).unwrap()
}
/// What a new handle reads of `id`.
fn read(store: &Store, id: ObjectId) -> StorageResult<Vec<Vec<u8>>> {
    fresh(store).reader().unwrap().read_objects(&[id])
}
fn without_lists(store: &Store) {
    let sql = "UPDATE object_location SET ancestors = NULL";
    store.observe().batch_execute(sql).unwrap();
}

/// Each version from `first` of each of `kinds` reads back, by its list and
/// without any, on a handle for each. It takes the lists of the Store away.
fn read_back(store: &Store, kinds: &[usize], first: usize, last: usize) {
    let read = |by: &str| {
        let session = store.open();
        each(kinds, |kind| {
            for at in first..=last {
                let fresh = Storage::new(session.storage.clone()).unwrap();
                let read = fresh.reader().unwrap().read_objects(&[version(at).id()]);
                let what = format!("version {at} of {} {by}", name_of(kind));
                let bytes = read.unwrap_or_else(|error| panic!("{what}: {error}"));
                assert!(bytes[0] == version(at).canonical(), "{what}");
            }
        });
    };
    read("by its list");
    without_lists(store);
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

/// How three versions are made after the child.
#[derive(Clone, Copy, Debug)]
struct Way {
    knows: Knows,
    captured: bool,
    handle: Handle,
    shown: Shown,
}
/// By plain Saves on a handle each, from the lists as they were left.
const PLAIN: Way = Way {
    knows: Knows::TheList,
    captured: false,
    handle: Handle::Each,
    shown: Shown::AsLeft,
};

/// What `layerfs store verify` runs comes to its end on chains past the cap and
/// names each child nobody can read. The bytes of the pages here are no pages,
/// which it says first.
fn verify_names_the_child(store: &Store, kinds: &[usize]) {
    let mut found = Vec::new();
    let seen = &mut |seen| found.push(seen);
    store.handles.diagnose(Default::default(), seen).unwrap();
    let files = kinds.iter().copied().filter(|kind| *kind <= 2);
    each(&files.collect::<Vec<_>>(), |kind| {
        let child = Some(version(CHILD).id());
        let named = found.iter().find(|seen| seen.object == child);
        let named = named.expect("the child is named");
        println!("VERIFY {} {named:?}", name_of(kind));
        let words = ["dependency chain depth", "dependency canonical work"];
        assert_eq!(named.outcome, Outcome::Fail);
        assert!(words.iter().any(|words| named.message.contains(words)));
    });
}

/// Three versions after the child of each of `kinds`, by Saves on a handle
/// each or on one: every one is stored within the cap and reads back.
fn versions_on(store: &Store, kinds: &[usize], way: Way) {
    let heavy = SIZE.get() == Size::Full;
    // Nobody can read the child without its list.
    let past = each(kinds, |kind| {
        if let Shown::Null | Shown::Empty = way.shown {
            let list: Option<&[u8]> = (way.shown == Shown::Empty).then_some(&[]);
            let sql = "UPDATE object_location SET ancestors = $1 WHERE object_id = $2";
            let child = version(CHILD).id();
            let changed = store
                .observe()
                .execute(sql, &[&list, &child.as_bytes().as_slice()]);
            assert_eq!(changed.unwrap(), 1);
        }
        if heavy {
            assert_too_heavy(store);
        }
        let child = lengths(store, CHILD);
        println!("CASE {way:?} {} child {child:?}", name_of(kind));
        child.1 > cap() || heavy
    });
    assert!(past.iter().all(|one| *one == past[0]), "two fixtures");
    let past = past[0];
    let mut handles = Vec::new();
    for at in CHILD + 1..=CHILD + 3 {
        if handles.is_empty() || way.handle == Handle::Each {
            let session = store.open();
            let new = |_| Storage::new(session.storage.clone()).unwrap();
            handles = each(kinds, new);
        }
        let mut handles = handles.iter();
        each(kinds, |kind| {
            let storage = handles.next().unwrap();
            let what = format!("version {at} of {}", name_of(kind));
            if way.shown == Shown::ReadFirst {
                let before = version(at - 1);
                let read = storage.reader().unwrap().read_objects(&[before.id()]);
                assert!(read.unwrap()[0] == before.canonical());
            }
            save(storage, way.knows, at, way.captured)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            let (list, chain) = lengths(store, at);
            println!("STORED {what} list {list:?} chain {chain} cap {}", cap());
            assert!(chain <= cap(), "{what} has {chain} deltas below it");
            assert!(list.is_none_or(|list| list <= cap()), "a list past the cap");
        });
    }
    if past {
        verify_names_the_child(store, kinds);
    }
    read_back(
        store,
        kinds,
        if past { CHILD + 1 } else { CHILD },
        CHILD + 3,
    );
    if past {
        // It took the lists away. A file or a chunk may have been read by its
        // list until then, on the record that lost.
        let session = store.open();
        each(kinds, |kind| {
            let fresh = Storage::new(session.storage.clone()).unwrap();
            let read = fresh.reader().unwrap().read_objects(&[version(CHILD).id()]);
            let refused = read.expect_err("the child reads").to_string();
            println!("CHILD of {} reads {refused}", name_of(kind));
            assert!(refused.contains(if heavy { "work" } else { "depth" }));
        });
    }
}

/// A Store where the child's own chain is `cap() + 3` long, with its true list:
/// what a race on a build before the fix could leave, each row stored alone.
fn past_the_cap(url: &str, tag: &str, kinds: &[usize]) -> Store {
    let deep = with_base(url, &format!("{tag}_deep"), 0, kinds, || cap() + 2);
    let storage = Storage::new(deep.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, each(kinds, |_| on_the_last(CHILD)));
    let store = new_store(url, tag);
    add_rows(&mut store.observe(), &deep.name);
    each(kinds, |_| {
        assert_eq!(lengths(&store, CHILD).1, cap() + 3);
    });
    store
}
/// With the whole list, and with none.
#[test]
fn past_the_cap_already_with_its_whole_list_or_none() {
    let Some(url) = url() else { return };
    let made = Made::new(past_the_cap(&url, "sl_past", &WITH_LEAF));
    for listed in [true, false] {
        let store = made.again();
        if !listed {
            without_lists(store);
        }
        let session = store.open();
        each(&WITH_LEAF, |kind| {
            let storage = Storage::new(session.storage.clone()).unwrap();
            for at in CHILD + 1..=CHILD + 3 {
                let what = format!("version {at} of {}, listed {listed}", name_of(kind));
                save(&storage, Knows::TheList, at, at % 2 == 0)
                    .unwrap_or_else(|error| panic!("{what}: {error}"));
                assert!(lengths(store, at).1 <= cap(), "{what}");
            }
        });
        read_back(store, &WITH_LEAF, CHILD + 1, CHILD + 3);
    }
}

/// A record on a base in flight, which loses to a chain at the cap whose
/// lists are too short. The record is noted, and before it is sent it is read
/// on the chain the rows make, not on a list, and stored again whole: no chain
/// past the cap, and nothing refused. With `last` selection's own checks are
/// off, and the choice is kept across the landing of its base.
#[test]
fn a_noted_record_on_a_short_list() {
    let Some(url) = url() else { return };
    let made = a_list_of_another_chain(&url, "sl_noted", &KINDS, || [0, cap() - 2]);
    let made = Made::new(made);
    for last in [false, true] {
        let store = made.again();
        each(&KINDS, |kind| a_noted_record(store, kind, last));
        read_back(store, &KINDS, CHILD, CHILD + 2);
    }
}
fn a_noted_record(store: &Store, kind: usize, last: bool) {
    let other = store.open();
    let race = Arc::new(Race::default());
    *race.before.lock().unwrap() = Some(Box::new(move || {
        KIND.set(kind);
        let theirs = Storage::new(other.storage.clone()).unwrap();
        crate::chains::save(&theirs, vec![on_the_last(CHILD + 1)]);
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.open().storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    let send = || {
        checks(&mine, !last);
        let save = mine.begin_save().unwrap();
        // The first one makes the Save look below the child.
        let beside = hinted(version(CHILD + 5), &version(CHILD));
        let mut objects = vec![beside, version(CHILD + 1)];
        // Enough of the kind to fill its packs, so that its record is sent.
        objects.extend((0..FILLERS).map(|nth| page(kind, 5_000 + nth, 0)));
        // The last one comes when the first wave is in flight.
        let later = objects.len() + LATER;
        let first = 1_000 * kind as u64;
        objects.extend(unlike_files(first..first + 100));
        objects.insert(later, on_the_last(CHILD + 2));
        race.until(later);
        for object in objects {
            race.gives();
            let taken = save.captured_sink().accept(object).is_ok();
            assert!(taken, "refused: {:?}", save.take_failure());
        }
        save.finish().expect("refused");
        race.assert_reached(later);
    };
    match last {
        true => kept(send),
        false => send(),
    }
    let noted = mine.save_work().recent[0].selection.index.unsettled;
    let (theirs, own) = (lengths(store, CHILD + 1), lengths(store, CHILD + 2));
    println!(
        "NOTED {} last {last}: {noted:?}, child+1 {theirs:?}, child+2 {own:?}",
        name_of(kind)
    );
    assert_eq!(theirs.1, cap(), "the other writer's");
    assert!(
        noted.iter().all(|count| *count > 0),
        "not reached: {noted:?}"
    );
    assert_eq!(own.1, 0, "on a chain at the cap");
}
/// Objects of a kind that fill its packs.
const FILLERS: u64 = 150;

/// The statement compares where the Save read a delta's base with that base's
/// row, on both paths: elsewhere it stores nothing.
#[test]
fn a_base_measured_elsewhere_is_refused() {
    let Some(url) = url() else { return };
    KIND.set(0);
    let made = with_base(&url, "sl_place_made", 1_000, &[0], || 1);
    crate::chains::save(
        &Storage::new(made.handles.storage.clone()).unwrap(),
        vec![on_the_last(CHILD)],
    );
    let target = Made::new(with_base(&url, "sl_place", 0, &[0], || 1));
    for captured in [false, true] {
        let store = target.again();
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
        assert_ne!(place(&made), place(store));
        let refused = publish(&batch).expect_err("the base is stored elsewhere");
        println!("PLACE captured {captured}: {refused:?}");
        assert!(format!("{refused:?}").contains("stored elsewhere than the Save read it"));
        assert_eq!(store.scalar(count), before);
        batch.bases = vec![place(store)];
        assert!(publish(&batch).unwrap().lost.is_empty());
        assert_eq!(store.scalar(count), before + 1);
        read_back(store, &[0], CHILD, CHILD);
    }
}

/// The depth a Save sends is held against the Store's own cap for the role,
/// whatever the lists say; nothing is stored past it. The statement has a list
/// of the roles, so each one is tried.
#[test]
fn a_count_past_the_cap_is_refused() {
    let Some(url) = url() else { return };
    let made = with_base(&url, "sl_count_made", 1_000, &EVERY, || 1);
    let old = Storage::new(made.handles.storage.clone()).unwrap();
    // In packs of their own, which their rows are sent with.
    each(&EVERY, |_| {
        crate::chains::save(&old, vec![on_the_last(CHILD)])
    });
    let target = Made::new(with_base(&url, "sl_count", 0, &EVERY, || 1));
    for captured in [false, true] {
        let store = target.again();
        let storage = &store.handles.storage;
        each(&EVERY, |kind| {
            let base = version(BASE).id();
            let mut batch = together(&made, &[(version(CHILD).id(), Some(base))]);
            let before = store.scalar("SELECT count(*) FROM object_location");
            let cap = u8::try_from(cap()).unwrap();
            for (depth, stored) in [(cap + 1, 0), (cap, 1)] {
                batch.depths = vec![depth];
                let ended = match captured {
                    true => storage.publish_captured(&batch),
                    false => storage.publish(&batch),
                };
                let kind = name_of(kind);
                println!("COUNT {depth} of {kind} captured {captured}: {ended:?}");
                assert_eq!(ended.is_ok(), stored == 1, "{kind}");
                if let Err(error) = ended {
                    assert!(format!("{error:?}").contains("past its depth cap"));
                }
                assert_eq!(
                    store.scalar("SELECT count(*) FROM object_location"),
                    before + stored,
                    "{kind}"
                );
            }
        });
        // A leaf's record names the ordinals of the Store it was made in.
        read_back(store, &EVERY[..7], CHILD, CHILD);
    }
}

/// No Save sends a base and its delta in one batch. The statement takes them
/// all the same: each gets the list of its chain, entry by entry.
#[test]
fn a_base_and_its_delta_in_one_batch_get_the_lists_of_their_chains() {
    let Some(url) = url() else { return };
    let kinds = [0, 2, 4, 9];
    let made = with_base(&url, "sl_both_made", 1_000, &kinds, || 2);
    let old = Storage::new(made.handles.storage.clone()).unwrap();
    crate::chains::save(&old, each(&kinds, |_| on_the_last(CHILD)));
    let store = Store::with_policy(&url, "sl_both", StoragePolicy::default());
    let storage = Storage::new(store.handles.storage.clone()).unwrap();
    crate::chains::save(&storage, each(&kinds, |_| version(BASE - 2)));
    crate::chains::save(&storage, each(&kinds, |_| on_the_last(BASE - 1)));
    let target = Made::new(store);
    let rows = each(&kinds, |_| {
        let base = version(BASE).id();
        [
            (base, Some(version(BASE - 1).id())),
            (beside(BASE).id(), None),
            (version(CHILD).id(), Some(base)),
        ]
    });
    let batch = together(&made, &rows.concat());
    for captured in [false, true] {
        let store = target.again();
        let sent = match captured {
            true => store.handles.storage.publish_captured(&batch),
            false => store.handles.storage.publish(&batch),
        };
        assert!(sent.unwrap().lost.is_empty());
        each(&kinds, |kind| {
            for (at, length) in [(BASE, 2), (CHILD, 3)] {
                assert_eq!(lengths(store, at), (Some(length), length));
                let id = version(at).id();
                let (stored, chain) = lists_of(store, &[id]).remove(&id).unwrap();
                assert_eq!(stored.unwrap(), chain, "version {at} of kind {kind}");
            }
        });
        read_back(store, &kinds, BASE, CHILD);
    }
}

#[test]
fn a_short_list() {
    let Some(url) = url() else { return };
    let made = a_list_of_another_chain(&url, "sl_short", &KINDS, || [0, cap() - 2]);
    let made = Made::new(made);
    let (captured, handle, knows) = (true, Handle::One, Knows::TheBase);
    for way in [
        PLAIN,
        Way { captured, ..PLAIN },
        Way { handle, ..PLAIN },
        Way { knows, ..PLAIN },
    ] {
        versions_on(made.again(), &KINDS, way);
    }
    // An extent leaf is read as a directory leaf is.
    for shown in [Shown::Null, Shown::Empty, Shown::ReadFirst] {
        for handle in [Handle::Each, Handle::One] {
            let way = Way {
                handle,
                shown,
                ..PLAIN
            };
            versions_on(made.again(), &[0, 2, 4, 9], way);
        }
    }
}
/// A leaf that lies on other ordinals than it was made on is not readable at
/// all, so only a long list can be tried on one.
#[test]
fn a_long_list() {
    let Some(url) = url() else { return };
    let made = a_list_of_another_chain(&url, "sl_long", &WITH_LEAF, || [cap() - 1, 0]);
    let made = Made::new(made);
    versions_on(made.again(), &WITH_LEAF, PLAIN);
    let way = Way {
        knows: Knows::TheBase,
        captured: true,
        ..PLAIN
    };
    versions_on(made.again(), &KINDS, way);
}
#[test]
fn past_the_cap_already_with_a_short_list() {
    let Some(url) = url() else { return };
    let store = a_list_of_another_chain(&url, "sl_past_short", &KINDS, || [0, cap() + 2]);
    versions_on(&store, &KINDS, PLAIN);
}
