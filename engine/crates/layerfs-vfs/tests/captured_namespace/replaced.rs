//! The earlier versions of files a rebuild replaced (#414), resolved together
//! by a construction that batches its base reads and one file at a time by
//! one that does not. Every case runs both over its own cold cache and
//! overlay on one stored base, and both must give the same root and offer the
//! same delta bases for the same objects.
use crate::common::{file, fixture, name, Fixture, Store};
use crate::harness::{create, unlink, write, Bench, T1};
use crate::producer::{release, take, Drive};
use layerfs_content::file::mapping::{decode_node_with_context, ExtentNode};
use layerfs_content::filesystem::{
    build_filesystem, DirectoryUpdate, FilesystemInput, FilesystemObjects, FilesystemResources,
    FilesystemRootId, InodeUpdate,
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, FileView,
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{CapturedNamespace, CapturedNamespaceWork};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

const PIECE: usize = 128 * 1024;
/// Length from which a file is stored in chunks.
const CHUNKED: usize = 128 * 1024;

/// Incompressible bytes fixed by `seed`.
fn bytes(seed: u64, length: usize) -> Vec<u8> {
    let mut state = (seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::with_capacity(length + 8);
    while out.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(length);
    out
}
/// `bytes` with a few inserted at `at`: the chunks after repeat, shifted.
fn inserted(mut bytes: Vec<u8>, at: usize) -> Vec<u8> {
    bytes.splice(at..at, *b"inserted");
    bytes
}

/// A stored base, with the name its test alone gives its overlays: tests run
/// as threads of one process, and an overlay is a file of its own.
struct Base {
    tag: &'static str,
    fixture: Fixture,
}
impl std::ops::Deref for Base {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fixture
    }
}
/// A stored base with `files` in its root directory.
fn base(tag: &'static str, files: &[(&str, Vec<u8>)]) -> Base {
    linked(tag, files, &[])
}
/// The same with `links`, second names of its files.
fn linked(tag: &'static str, files: &[(&str, Vec<u8>)], links: &[(&str, &str)]) -> Base {
    let b = Bench::over(tag, fixture(), 64 << 20);
    let mut drive = Drive::new(&b);
    for (path, bytes) in files {
        drive.create(path, 0o644);
        for (index, piece) in bytes.chunks(PIECE).enumerate() {
            drive.write(path, (index * PIECE) as u64, piece);
        }
    }
    for (file, link) in links {
        drive.link(file, link);
    }
    let root = drive.build(tag).install(&b);
    let fixture = over(&b.fixture, root);
    Base { tag, fixture }
}
fn over(from: &Fixture, root: FilesystemRootId) -> Fixture {
    Fixture {
        store: from.store.clone(),
        root,
        scope: from.scope,
        bytes: from.bytes.clone(),
    }
}
/// The content root the base holds for `path`.
fn root_of(base: &Base, path: &str) -> ObjectId {
    let b = Bench::over(
        &format!("{}-root", base.tag),
        over(base, base.root),
        1 << 20,
    );
    let serial = b.lookup(1, path).unwrap().serial;
    let view = b.workspace.base().unwrap();
    view.values(&[serial]).unwrap()[0].unwrap().content_root
}

/// What an attempt builds, apart from the Store: an object lost there is not
/// brought back by being built again. It keeps what each object was offered.
#[derive(Clone)]
struct Saved {
    stored: Store,
    built: Store,
    offers: BTreeMap<ObjectId, (ObjectRole, String)>,
}
impl AuthenticatedObjects for Saved {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let built = self.built.objects.lock().unwrap();
        let stored = self.stored.objects.lock().unwrap();
        ids.iter()
            .map(|id| built.get(id).or_else(|| stored.get(id)).cloned())
            .map(|found| found.ok_or(ContentError::MissingObject))
            .collect()
    }
}
impl FinalizedConsumer for Saved {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let offer = (object.role(), format!("{:?}", object.predecessors()));
        self.offers.insert(object.id(), offer);
        self.built.accept(object)
    }
}

struct Attempt {
    result: Result<FilesystemRootId, ContentError>,
    offers: BTreeMap<ObjectId, (ObjectRole, String)>,
    work: CapturedNamespaceWork,
    /// Object demands on the base, and the canonical bytes they served.
    demands: u64,
    served: u64,
    length_demands: u64,
    length_batches: u64,
}
/// Replaces `files` in a cold Workspace over `base` and captures it once.
fn attempt(base: &Base, cache: usize, batched: bool, files: &[(&str, Vec<u8>)]) -> Attempt {
    attempt_over(base, cache, batched, files, &[], None)
}
/// The same with `edited` files written in place, over as many bytes, and the
/// length of `lost` gone from the Store once everything is written.
fn attempt_over(
    base: &Base,
    cache: usize,
    batched: bool,
    files: &[(&str, Vec<u8>)],
    edited: &[(&str, Vec<u8>)],
    lost: Option<ObjectId>,
) -> Attempt {
    let b = Bench::over(&format!("{}-try", base.tag), over(base, base.root), cache);
    b.allocator.next.store(1_000_000, Ordering::Relaxed);
    for (path, bytes) in edited {
        let serial = b.lookup(1, path).unwrap().serial;
        b.applied(write(serial, 0, bytes), T1);
    }
    for (path, bytes) in files {
        if b.lookup(1, path).is_some() {
            b.applied(unlink(1, path), T1);
        }
        let serial = b.applied(create(1, path), T1).unwrap().serial;
        for (index, piece) in bytes.chunks(PIECE).enumerate() {
            b.applied(write(serial, (index * PIECE) as u64, piece), T1);
        }
    }
    let lengths = &b.fixture.store.lengths;
    let length = lost.map(|id| (id, lengths.lock().unwrap().remove(&id).unwrap()));
    let out = constructed(&b, batched);
    lengths.lock().unwrap().extend(length);
    out
}
fn constructed(b: &Bench, batched: bool) -> Attempt {
    let store = &b.fixture.store;
    let counts = || {
        [
            &store.batches,
            &store.served,
            &store.length_demands,
            &store.length_batches,
        ]
        .map(|count| count.load(Ordering::Relaxed))
    };
    let mut saved = Saved {
        stored: store.clone(),
        built: Store::default(),
        offers: BTreeMap::new(),
    };
    let taken = take(b);
    let policy = ConstructionPolicy::frozen_default();
    let before = counts();
    let namespace_notes = crate::map_notes::standalone_notes();
    let shared_file_rows = crate::map_notes::SharedRows::default();
    let file_notes = move |serial: u64| -> Box<dyn layerfs_content::IndexedEditBacking> {
        Box::new(crate::map_notes::MapNotes::new(
            shared_file_rows.clone(),
            serial,
            None,
        ))
    };
    let attempt = Timing::disabled("replaced", |timing| {
        let producer = CapturedNamespace::new(
            &b.workspace,
            &b.overlay,
            taken.reader,
            taken.operation,
            namespace_notes,
            &file_notes,
        )
        .with_inode_read_ahead(batched);
        Ok::<_, ContentError>(producer.construct(
            policy,
            &policy.capacities(),
            &saved.clone(),
            &mut saved,
            timing.child("construct"),
        ))
    })
    .0
    .unwrap();
    let after = counts();
    let result = attempt.result.as_ref().map(|result| result.root);
    let out = Attempt {
        result: result.map_err(Clone::clone),
        offers: saved.offers,
        work: attempt.custody.work,
        demands: after[0] - before[0],
        served: after[1] - before[1],
        length_demands: after[2] - before[2],
        length_batches: after[3] - before[3],
    };
    release(b, taken, attempt.custody);
    out
}
/// Both ways over one cache size: same root, same objects, same offers.
fn alike(base: &Base, cache: usize, files: &[(&str, Vec<u8>)]) -> [Attempt; 2] {
    let both = [false, true].map(|batched| attempt(base, cache, batched, files));
    let [alone, together] = &both;
    assert_eq!(alone.result, together.result);
    alone.result.as_ref().unwrap();
    assert!(
        alone.offers == together.offers,
        "the same objects and bases"
    );
    assert_eq!(
        alone.work.predecessors_offered,
        together.work.predecessors_offered
    );
    println!(
        "REPLACED cache {cache}: demands {} -> {}, served {} -> {}, mapping batches {}",
        alone.demands,
        together.demands,
        alone.served,
        together.served,
        together.work.earlier_version_batches
    );
    both
}

/// The leaves of the chunked file `root` with the offset each starts at.
fn leaves(store: &Store, root: ObjectId) -> Vec<(u64, ObjectId)> {
    let read = |id: ObjectId| store.objects.lock().unwrap()[&id].clone();
    let state = FileView::from_canonical(root, std::sync::Arc::new(read(root)))
        .unwrap()
        .file_state()
        .unwrap()
        .expect("a chunked file");
    assert_eq!(state.tree_level, 1, "a branch over leaves");
    let top = decode_node_with_context(&read(state.mapping_root), true).unwrap();
    let ExtentNode::Branch { children, .. } = top else {
        panic!("a leaf at the top");
    };
    let mut start = 0;
    children
        .iter()
        .map(|child| {
            let at = std::mem::replace(&mut start, child.cumulative_logical_end);
            (at, child.child_object_id)
        })
        .collect()
}

const LARGE: usize = 5_000_000;
const DEEP: [&str; 3] = ["deep0", "deep1", "deep2"];

#[test]
fn mappings_of_two_levels_are_read_a_level_at_a_time_in_bounded_runs() {
    let files: Vec<_> = (0..3).map(|n| (DEEP[n], bytes(n as u64, LARGE))).collect();
    let base = base("replaced-deep", &files);
    for path in DEEP {
        assert!(leaves(&base.store, root_of(&base, path)).len() > 1);
    }
    let changed: Vec<_> = files
        .into_iter()
        .map(|(path, bytes)| (path, inserted(bytes, LARGE / 3)))
        .collect();
    // One run of three files; a run a file; and mappings larger than a batch,
    // each left to its own file. Two levels are two batches a run.
    for (cache, batches) in [(64 << 20, 2), (100 << 10, 6), (40 << 10, 0)] {
        let [alone, together] = alike(&base, cache, &changed);
        assert_eq!(together.work.earlier_version_batches, batches, "{cache}");
        assert_eq!(together.work.predecessors_offered, 3);
        assert!(together.demands < alone.demands, "{cache}");
        assert_eq!((alone.length_demands, alone.length_batches), (3, 0));
        assert_eq!((together.length_demands, together.length_batches), (0, 1));
    }
}

#[test]
fn whole_files_that_grew_are_read_once_in_as_many_batches_as_their_bytes_need() {
    const NAMES: [&str; 7] = ["g0", "g1", "g2", "g3", "g4", "g5", "g6"];
    const LENGTH: usize = 100_000;
    let files: Vec<_> = (0..7)
        .map(|n| (NAMES[n], bytes(n as u64, LENGTH)))
        .collect();
    let base = base("replaced-grown", &files);
    let changed: Vec<_> = (0..7)
        .map(|n| (NAMES[n], bytes(n as u64, CHUNKED + 20_000)))
        .collect();
    // A batch of one root, and a cache that holds four: read again for its
    // own file, each root would be served twice.
    let [_, together] = alike(&base, 440 << 10, &changed);
    let served = 7 * LENGTH as u64;
    assert!((served..served + served / 7).contains(&together.served));
    assert_eq!(together.work.earlier_version_batches, 0, "no mapping");
    // Three roots a batch, more than one batch.
    let [alone, together] = alike(&base, 1300 << 10, &changed);
    assert!((served..served + served / 7).contains(&together.served));
    assert_eq!(alone.demands - together.demands, 7 - 3);
}

#[test]
fn a_mapping_is_read_no_further_than_the_new_file_reaches() {
    let base = base("replaced-shorter", &[("shorter", bytes(1, LARGE))]);
    let changed = [("shorter", inserted(bytes(1, 200_000), 1_000))];
    let leaves = leaves(&base.store, root_of(&base, "shorter"));
    let sound = alike(&base, 64 << 20, &changed);
    let lose = |(_, id): (u64, ObjectId)| base.store.objects.lock().unwrap().remove(&id).unwrap();
    // A page past the new file's end is not needed, by either way.
    let kept = lose(leaves[1]);
    let damaged = alike(&base, 64 << 20, &changed);
    assert_eq!(damaged[1].result, sound[1].result);
    base.store.objects.lock().unwrap().insert(leaves[1].1, kept);
    // One the alignment walks refuses both.
    lose(leaves[0]);
    for batched in [false, true] {
        assert!(attempt(&base, 64 << 20, batched, &changed).result.is_err());
    }
}

#[test]
fn a_file_written_again_unchanged_is_checked_where_it_is_stored() {
    const NAMES: [&str; 5] = ["s0", "s1", "s2", "s3", "s4"];
    let files: Vec<_> = (0..5)
        .map(|n| (NAMES[n], bytes(n as u64, 90_000)))
        .collect();
    let base = base("replaced-same", &files);
    // One batch for all; two roots a batch; and roots larger than a batch.
    for (cache, batches) in [(64 << 20, 1), (800 << 10, 3), (200 << 10, 5)] {
        let [alone, together] = alike(&base, cache, &files);
        assert_eq!(alone.demands - together.demands, 5 - batches, "{cache}");
        assert!(together.served <= alone.served, "{cache}");
    }
    let mut changed = files.clone();
    changed[2].1[7] ^= 1;
    let lost = root_of(&base, NAMES[2]);
    let gone = base.store.objects.lock().unwrap().remove(&lost).unwrap();
    for cache in [64 << 20, 200 << 10] {
        for batched in [false, true] {
            let same = attempt(&base, cache, batched, &files);
            assert!(same.result.is_err(), "{cache} {batched}");
        }
        // Not equal: read all the same, before the file is built.
        for batched in [false, true] {
            let other = attempt_over(&base, cache, batched, &changed, &[], Some(lost));
            assert!(other.result.is_err(), "other bytes, {cache} {batched}");
        }
    }
    // Damaged rather than lost: other bytes under the same identity.
    let mut other = gone;
    *other.last_mut().unwrap() ^= 1;
    base.store.objects.lock().unwrap().insert(lost, other);
    for batched in [false, true] {
        for bytes in [&files, &changed] {
            assert!(attempt(&base, 64 << 20, batched, bytes).result.is_err());
        }
    }
}

/// A file that comes out equal to the earlier version of another one: the
/// Save keeps that stored object too, and it was read as the other's.
#[test]
fn files_that_trade_their_bytes_are_checked_where_they_are_stored() {
    let (one, two, chunked) = (bytes(1, 9_000), bytes(2, 9_000), bytes(3, 200_000));
    let files = [
        ("chunked", chunked.clone()),
        ("one", one.clone()),
        ("two", two.clone()),
    ];
    let base = base("replaced-traded", &files);
    type Files<'a> = Vec<(&'a str, Vec<u8>)>;
    // The version lost, the files replaced, and those written in place.
    let cases: [(&str, Files, Files); 4] = [
        (
            "one",
            vec![("one", two.clone()), ("two", one.clone())],
            vec![],
        ),
        (
            "two",
            vec![("one", two.clone()), ("two", one.clone())],
            vec![],
        ),
        ("two", vec![("two", bytes(4, 9_000))], vec![("one", two)]),
        (
            "chunked",
            vec![("chunked", bytes(5, 9_000)), ("one", chunked)],
            vec![],
        ),
    ];
    for (n, (lost, replaced, edited)) in cases.iter().enumerate() {
        let built = |batched| attempt_over(&base, 64 << 20, batched, replaced, edited, None).result;
        assert_eq!(built(false).unwrap(), built(true).unwrap(), "case {n}");
        let root = root_of(&base, lost);
        let gone = base.store.objects.lock().unwrap().remove(&root).unwrap();
        for batched in [false, true] {
            assert!(built(batched).is_err(), "case {n}, {lost} lost, {batched}");
        }
        base.store.objects.lock().unwrap().insert(root, gone);
    }
}

/// The same with the two files on different pages of captured inodes: the
/// one that kept its page's bytes is refused by the other's page.
#[test]
fn files_that_trade_their_bytes_across_pages_are_checked_too() {
    let names: Vec<String> = (0..1_100).map(|n| format!("t{n:04}")).collect();
    let mut files: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(n, name)| (name.as_str(), bytes(n as u64, 300)))
        .collect();
    let base = base("replaced-pages", &files);
    let last = files.len() - 1;
    let (first, other) = (files[0].1.clone(), files[last].1.clone());
    files[0].1 = other;
    files[last].1 = first;
    alike(&base, 64 << 20, &files);
    for lost in [0, last] {
        let root = root_of(&base, files[lost].0);
        let gone = base.store.objects.lock().unwrap().remove(&root).unwrap();
        for batched in [false, true] {
            let traded = attempt(&base, 64 << 20, batched, &files);
            assert!(traded.result.is_err(), "{lost} lost, {batched}");
        }
        base.store.objects.lock().unwrap().insert(root, gone);
    }
}

/// What a file can be, written again with the bytes it had: one of two names
/// of an inode, empty (its root is a state object, as a chunked file's), and
/// chunked. Each lost root refuses the Commit, by either way.
#[test]
fn a_hardlink_an_empty_and_a_chunked_file_written_again_are_checked_too() {
    let files = [
        ("chunked", bytes(3, 200_000)),
        ("empty", Vec::new()),
        ("name", bytes(4, 3_000)),
    ];
    let base = linked("replaced-kinds", &files, &[("name", "other")]);
    let mut again = files.to_vec();
    again.push(("other", bytes(4, 3_000)));
    let [alone, together] = alike(&base, 64 << 20, &again);
    assert_eq!(together.work.predecessors_offered, 4);
    // Three roots in one demand, then a mapping; nothing is read twice.
    assert_eq!(
        (together.demands, together.served),
        (alone.demands - 2, alone.served)
    );
    for (path, _) in &files {
        let root = root_of(&base, path);
        let held = |object: Option<Vec<u8>>| {
            let mut objects = base.store.objects.lock().unwrap();
            let before = objects.remove(&root);
            objects.extend(object.map(|object| (root, object)));
            before.unwrap()
        };
        let sound = held(None);
        for batched in [false, true] {
            let lost = attempt(&base, 64 << 20, batched, &again);
            assert!(lost.result.is_err(), "{path} lost, {batched}");
        }
        let mut other = sound.clone();
        *other.last_mut().unwrap() ^= 1;
        base.store.objects.lock().unwrap().insert(root, other);
        for batched in [false, true] {
            let damaged = attempt(&base, 64 << 20, batched, &again);
            assert!(damaged.result.is_err(), "{path} damaged, {batched}");
        }
        held(Some(sound));
    }
    assert!(attempt(&base, 64 << 20, true, &again).result.is_ok());
}

/// Every name of the directory is one base file (serial 2), so the base is
/// small while each name replaced is a hint of its own.
#[test]
fn names_past_the_hint_limit_offer_nothing_in_a_batch_too() {
    const LIMIT: usize = 65_536;
    const NAMES: usize = LIMIT + 700;
    let from = fixture();
    let stored = crate::oracle::table(&from.store, from.root);
    let inodes: Vec<InodeUpdate> = [1, 2]
        .map(|serial| InodeUpdate {
            serial,
            value: stored[&serial],
        })
        .into();
    assert_eq!(inodes[1].value.kind, InodeKind::RegularFile);
    let names: Vec<String> = (0..NAMES).map(|n| format!("n{n:05}")).collect();
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: names.iter().map(|n| (name(n), Some(2))).collect(),
    }];
    let mut sink = from.store.clone();
    let mut objects = FilesystemObjects::new(&from.store, &mut sink);
    let input = FilesystemInput {
        base: None,
        scope: from.scope,
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &[1, 2],
        resources: FilesystemResources::default(),
    };
    let root = build_filesystem(&mut objects, &input, None).unwrap().root;
    let base = Base {
        tag: "replaced-limit",
        fixture: over(&from, root),
    };
    // The first name replaces nothing: the limit falls inside a page.
    let replaced = names
        .iter()
        .enumerate()
        .map(|(n, name)| (name.as_str(), n.to_le_bytes().to_vec()));
    let files: Vec<(&str, Vec<u8>)> = std::iter::once(("fresh", b"fresh".to_vec()))
        .chain(replaced)
        .collect();
    let together = attempt(&base, 64 << 20, true, &files);
    together.result.unwrap();
    assert_eq!(together.work.predecessors_offered, LIMIT as u64);
    // The first names are offered the file they replace, the rest nothing.
    let offered = format!("{:?}", inodes[1].value.content_root);
    let scratch = Store::default();
    for (n, (_, bytes)) in files[1..].iter().enumerate() {
        let (role, offers) = &together.offers[&file(&scratch, bytes)];
        assert_eq!(*role, ObjectRole::WholeFile);
        assert_eq!(offers.contains(&offered), n < LIMIT, "name {n}: {offers}");
    }
}
