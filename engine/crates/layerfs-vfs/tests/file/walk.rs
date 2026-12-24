//! A walk of a cold base tree reads the directories it has ahead in windows,
//! and the lengths of their files once it has looked at files, also when
//! several walks of the tree go on side by side; any other lookup reads what
//! it needs and nothing more. Public API over a content-built base.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemRootId, InodeScope, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_vfs::{
    BaseStat, BaseView, CanonicalCache, CanonicalClient, Need, SiblingReads, VisitFacts,
    WorkspaceResult,
};
use std::{
    cell::Cell,
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
};

/// The root holds this many directories, `d00` and on, each with three below
/// it, `s0` to `s2`. Every directory but the root holds five files.
const TOP: u64 = 40;
const BELOW: u64 = 3;
const FILES: u64 = 5;

struct Tree {
    store: Store,
    /// Whether the Store fails every demand for objects.
    down: Arc<AtomicBool>,
    root: FilesystemRootId,
    scope: InodeScope,
    cache: Arc<CanonicalCache>,
    view: BaseView,
    /// What the walks' cache answers without the Store.
    resident: BaseView,
    /// The most demands for objects one lookup made.
    most: Cell<u64>,
}

/// The reads of one operation as a daemon has them: its first failure is its
/// answer from then on, and a guess's is too, but for one object's own.
#[derive(Clone)]
struct Operation {
    store: Store,
    down: Arc<AtomicBool>,
    cache: Arc<CanonicalCache>,
    failure: Arc<OnceLock<ContentError>>,
    guesses: bool,
}
impl Operation {
    fn client(self) -> Arc<CanonicalClient> {
        let (lengths, cache) = (Arc::new(self.store.clone()), self.cache.clone());
        let operation = Arc::new(self);
        let client = CanonicalClient::with_cache(operation.clone(), Some(lengths), cache);
        Arc::new(client.with_sibling_reads(operation))
    }
}
impl AuthenticatedObjects for Operation {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if let Some(failure) = self.failure.get() {
            return Err(failure.clone());
        }
        let read = if self.down.load(Ordering::Relaxed) {
            self.store.batches.fetch_add(1, Ordering::Relaxed);
            Err(ContentError::ProviderFailure { what: "down" })
        } else {
            self.store.read_canonical_batch(ids)
        };
        read.inspect_err(|failure| {
            if !self.guesses || *failure != ContentError::MissingObject {
                drop(self.failure.set(failure.clone()));
            }
        })
    }
}
impl SiblingReads for Operation {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.store.read_canonical_each(ids)
    }
    fn guessing(&self) -> Option<Arc<CanonicalClient>> {
        let guess = Self {
            guesses: true,
            ..self.clone()
        };
        Some(guess.client())
    }
}

/// Serials go level by level, directories first, as `d00` is 2.
fn tree() -> Tree {
    let store = Store::default();
    let mut places = vec![(0, String::new())];
    places.extend((0..TOP).map(|top| (1, format!("d{top:02}"))));
    for top in 0..TOP {
        places.extend((0..BELOW).map(|below| (2 + top, format!("s{below}"))));
    }
    let value = |kind, content_root| InodeValue {
        kind,
        content_root,
        metadata_root: InodeMetadata::Root(metadata(&store, kind)),
        namespace_ref_count: 0,
    };
    let new = ObjectId::for_bytes(b"new-directory");
    let serials = 1..=places.len() as u64;
    let mut inodes: Vec<InodeUpdate> = (serials.clone())
        .map(|serial| InodeUpdate {
            serial,
            value: value(InodeKind::Directory, new),
        })
        .collect();
    let mut directories: Vec<DirectoryUpdate> = serials
        .map(|parent| DirectoryUpdate {
            parent,
            changes: vec![],
        })
        .collect();
    for (at, (parent, place)) in places.iter().enumerate().skip(1) {
        for n in 0..FILES {
            let content = file(&store, format!("{parent} {place} {n}").as_bytes());
            let serial = inodes.len() as u64 + 1;
            inodes.push(InodeUpdate {
                serial,
                value: value(InodeKind::RegularFile, content),
            });
            let changes = &mut directories[at].changes;
            changes.push((name(&format!("f{n}")), Some(serial)));
        }
        let changes = &mut directories[*parent as usize - 1].changes;
        changes.push((name(place), Some(at as u64 + 1)));
    }
    let all: Vec<u64> = inodes.iter().map(|inode| inode.serial).collect();
    let scope = scope_for_seed([31; 32]);
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let input = FilesystemInput {
        base: None,
        scope,
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &all,
        resources: FilesystemResources::default(),
    };
    let root = build_filesystem(&mut objects, &input, None).unwrap().root;
    Tree::open(store, root, scope, CanonicalCache::new(8 * 1024 * 1024))
}

impl Tree {
    /// The tree at `root` with nothing in memory.
    fn open(
        store: Store,
        root: FilesystemRootId,
        scope: InodeScope,
        cache: CanonicalCache,
    ) -> Self {
        let cache = Arc::new(cache);
        let down = Arc::new(AtomicBool::new(false));
        let client = Self::operation(&store, &down, &cache).client();
        let view = BaseView::open(client, root, scope).unwrap();
        let resident = view.with_client(Arc::new(CanonicalClient::resident(cache.clone())));
        Tree {
            store,
            down,
            root,
            scope,
            cache,
            view,
            resident,
            most: Cell::new(0),
        }
    }
    fn operation(store: &Store, down: &Arc<AtomicBool>, cache: &Arc<CanonicalCache>) -> Operation {
        Operation {
            store: store.clone(),
            down: down.clone(),
            cache: cache.clone(),
            failure: Arc::default(),
            guesses: false,
        }
    }
    /// One LOOKUP of the kernel: from memory, or else from the Store.
    fn look_up(&self, parent: u64, child: &str) -> WorkspaceResult<u64> {
        let need = [Need::Name(parent, name(child))];
        let known = VisitFacts::default().supply(&self.resident, &need, None);
        if known.is_err() {
            let operation = Self::operation(&self.store, &self.down, &self.cache).client();
            let before = self.demands().0;
            let read = VisitFacts::default().supply(&self.view.with_client(operation), &need, None);
            self.most
                .set(self.most.get().max(self.demands().0 - before));
            read?;
        }
        Ok(self.resident.child(parent, &name(child))?.serial)
    }
    /// The directories whose pages are in memory.
    fn known(&self) -> BTreeSet<u64> {
        (2..=1 + DIRECTORIES)
            .filter(|serial| self.resident.list(*serial, None, 1, usize::MAX).is_ok())
            .collect()
    }
    /// Walks side by side, one directory each in turn: the walk of each of
    /// `parts` looks up those directories `d..` and those below them depth
    /// first, and each one's files when `files`. Names what failed.
    fn walk(&self, parts: &[std::ops::Range<u64>], files: bool) -> Vec<String> {
        let places = |top: u64| {
            let below = (0..BELOW).map(move |below| (top, 2 + top, format!("s{below}")));
            std::iter::once((top, 1, format!("d{top:02}"))).chain(below)
        };
        let mut walks: Vec<_> = parts
            .iter()
            .cloned()
            .map(|part| part.flat_map(places))
            .collect();
        let mut failed = Vec::new();
        for turn in 0.. {
            let at = turn % walks.len();
            let Some((top, parent, place)) = walks[at].next() else {
                break;
            };
            match self.look_up(parent, &place) {
                Ok(serial) if files => {
                    for n in 0..FILES {
                        self.look_up(serial, &format!("f{n}")).unwrap();
                    }
                }
                Ok(_) => {}
                Err(_) => failed.push(format!("d{top:02}/{place}")),
            }
        }
        failed
    }
    /// Demands of the Store so far: for objects, and for lengths.
    fn demands(&self) -> (u64, u64) {
        let lengths = self.store.length_batches.load(Ordering::Relaxed)
            + self.store.length_demands.load(Ordering::Relaxed);
        (self.store.batches.load(Ordering::Relaxed), lengths)
    }
    /// A stat and child-directory count of `serial` in `view`.
    fn facts(view: &BaseView, serial: u64) -> (BaseStat, u64) {
        let stat = view.stat(serial).unwrap();
        let below = match stat.value.kind {
            InodeKind::Directory => view.subdirs(stat.value).unwrap(),
            _ => 0,
        };
        (stat, below)
    }
}

/// Object and length demands of the walks of `parts` over a cold tree.
fn cold_walks(parts: &[std::ops::Range<u64>], files: bool) -> (Tree, u64, u64) {
    let tree = tree();
    let before = tree.demands();
    assert_eq!(tree.walk(parts, files), Vec::<String>::new());
    let after = tree.demands();
    (tree, after.0 - before.0, after.1 - before.1)
}
const DIRECTORIES: u64 = TOP * (1 + BELOW);
/// A window costs a few demands. Without one, each directory costs its page,
/// its entries' values and its files' lengths.
const DEMANDS: u64 = DIRECTORIES / 5;

#[test]
fn a_walk_reads_ahead_in_windows_and_answers_the_same() {
    let (tree, objects, lengths) = cold_walks(std::slice::from_ref(&(0..TOP)), true);
    assert!(
        objects <= DEMANDS && lengths <= DEMANDS / 4,
        "{objects} object and {lengths} length demands for {DIRECTORIES} directories"
    );
    let memory = CanonicalCache::new(8 * 1024 * 1024);
    let alone = Tree::open(tree.store.clone(), tree.root, tree.scope, memory);
    for serial in 2..=1 + DIRECTORIES * (1 + FILES) {
        let walked = Tree::facts(&tree.resident, serial);
        assert_eq!(walked, Tree::facts(&alone.view, serial), "serial {serial}");
    }
}

#[test]
fn walks_side_by_side_each_keep_their_own_way() {
    let parts = [0..10, 10..20, 20..30, 30..40];
    let (_, objects, lengths) = cold_walks(&parts, true);
    // Each walk's first directory has no window yet and asks its files'
    // lengths itself; the windows then carry all four walks the rest of the
    // way. Without read-ahead, 160 directories would cost their own.
    assert!(
        objects <= 2 * DEMANDS && lengths <= DEMANDS,
        "{objects} object and {lengths} length demands for {DIRECTORIES} directories"
    );
}

#[test]
fn a_walk_that_looks_at_no_file_asks_for_no_length() {
    let (_, objects, lengths) = cold_walks(std::slice::from_ref(&(0..TOP)), false);
    assert!(objects <= DEMANDS, "{objects} object demands");
    assert_eq!(lengths, 0);
}

#[test]
fn a_lookup_no_walk_led_to_reads_its_own_directory_alone() {
    let tree = tree();
    let mut read = BTreeSet::new();
    // A path down, a directory listed before its first, one far behind both
    // and one below it that is not its first.
    for (parent, place) in [(1, "d07"), (9, "s1"), (1, "d03"), (1, "d20"), (22, "s1")] {
        read.insert(tree.look_up(parent, place).unwrap());
        assert_eq!(tree.known(), read, "after {place}");
    }
}

/// A walk begins where such a lookup is followed by the one after it.
#[test]
fn a_lookup_far_ahead_of_a_walk_reads_its_own_directory_alone() {
    let (tree, ..) = cold_walks(std::slice::from_ref(&(0..1)), true);
    let mut read = tree.known();
    for place in ["d30", "d36"] {
        read.insert(tree.look_up(1, place).unwrap());
        assert_eq!(tree.known(), read, "after {place}");
    }
    let next = tree.look_up(1, "d37").unwrap();
    assert_eq!(tree.known().difference(&read).count(), 3);
    assert!(tree.known().contains(&next));
}

/// What was read once may have left the memory again, all but its count of
/// child directories.
#[test]
fn directories_that_left_the_memory_are_read_with_the_others() {
    let (cold, ..) = cold_walks(std::slice::from_ref(&(0..TOP)), true);
    // Without decoded pages, so that nothing but the pages keeps them.
    let memory = CanonicalCache::with_decoded(1024 * 1024, 0);
    let tree = Tree::open(cold.store.clone(), cold.root, cold.scope, memory);
    assert_eq!(
        tree.walk(std::slice::from_ref(&(10..20)), true),
        Vec::<String>::new()
    );
    assert!(!tree.known().is_empty());
    let other: Vec<ObjectId> = (0..32)
        .map(|n| {
            let bytes = vec![n; 64 * 1024];
            let id = ObjectId::for_bytes(&bytes);
            tree.store.objects.lock().unwrap().insert(id, bytes);
            id
        })
        .collect();
    let reads = Tree::operation(&tree.store, &tree.down, &tree.cache).client();
    reads.read_canonical_batch(&other).unwrap();
    assert_eq!(tree.known(), BTreeSet::new());
    tree.most.set(0);
    assert_eq!(
        tree.walk(std::slice::from_ref(&(0..TOP)), true),
        Vec::<String>::new()
    );
    let (most, usual) = (tree.most.get(), cold.most.get());
    assert!(most <= usual, "{most} demands for one lookup, not {usual}");
}

/// A window that fails as a whole is the lookup's answer.
#[test]
fn a_store_that_is_down_is_asked_once_by_each_lookup() {
    let (tree, ..) = cold_walks(std::slice::from_ref(&(0..1)), false);
    let before = tree.demands().0;
    tree.down.store(true, Ordering::Relaxed);
    let failed = tree.walk(std::slice::from_ref(&(1..TOP)), false);
    assert!(!failed.is_empty());
    assert_eq!(tree.demands().0 - before, failed.len() as u64);
}

#[test]
fn a_directory_a_window_cannot_read_fails_its_own_lookup_alone() {
    // One at the top of the tree, then one below another.
    for (top, below) in [("d12", None), ("d10", Some("s1"))] {
        let tree = tree();
        let mut broken = tree.view.child(1, &name(top)).unwrap();
        let mut fails = vec![format!("{top}/{top}")];
        fails.extend((0..BELOW).map(|below| format!("{top}/s{below}")));
        if let Some(below) = below {
            broken = tree.view.child(broken.serial, &name(below)).unwrap();
            fails = vec![format!("{top}/{below}")];
        }
        let page = broken.value.content_root;
        assert!(tree.store.objects.lock().unwrap().remove(&page).is_some());
        let memory = CanonicalCache::new(8 * 1024 * 1024);
        let tree = Tree::open(tree.store, tree.root, tree.scope, memory);
        assert_eq!(tree.walk(std::slice::from_ref(&(0..TOP)), true), fails);
    }
}
