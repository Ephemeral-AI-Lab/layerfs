//! Trees built from a path model, merged and stamped through the public API,
//! over objects held in memory with every read counted.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};

use layerfs_content::filesystem::name::symlink::emit_symlink;
use layerfs_content::filesystem::tree::attribute::{portable_root, PortableMetadata};
use layerfs_content::filesystem::{scope_for_seed, FilesystemRootId, SymlinkTarget};
use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::merge::{
    merge_roots, stamp_branch_merge, MergeInput, MergeTimeContext, Rules, RulesFrom, WalkSide,
};
use layerfs_content::{
    apply_edits, build_filesystem, construct_bytes, AuthenticatedObjects, ConstructionPolicy,
    ContentError, ContentResult, DirectoryUpdate, Edit, EditRecordApply, EditRecordChange,
    EditRecordExpected, EditRecordKey, EditRequest, FilesystemInput, FilesystemObjects,
    FilesystemResources, FinalizedConsumer, FinalizedObject, IndexedEditBacking, InodeUpdate,
    ObjectId, PathName,
};
use layerfs_telemetry::timer::Timing;

use crate::edits::{Edits, Parts};

/// Objects in memory, with the reads of each one counted.
#[derive(Default)]
pub struct Store {
    objects: RefCell<HashMap<ObjectId, Vec<u8>>>,
    reads: RefCell<HashMap<ObjectId, u64>>,
    total: Cell<u64>,
    /// Requests answered, whatever each asked for.
    demands: Cell<u64>,
    /// Whether the lengths of objects are known without a read of them.
    pub lengths: Cell<bool>,
    files: RefCell<HashMap<Vec<u8>, ObjectId>>,
}

impl Store {
    /// Reads of one object since the last [`Store::forget_reads`].
    pub fn reads_of(&self, id: ObjectId) -> u64 {
        self.reads.borrow().get(&id).copied().unwrap_or(0)
    }

    /// Every object read since the last [`Store::forget_reads`].
    pub fn reads(&self) -> u64 {
        self.total.get()
    }

    /// Requests since the last [`Store::forget_reads`].
    pub fn demands(&self) -> u64 {
        self.demands.get()
    }

    pub fn forget_reads(&self) {
        self.demands.set(0);
        self.reads.borrow_mut().clear();
        self.total.set(0);
    }

    /// The root of one file's bytes, constructed once per distinct bytes.
    fn file(&self, bytes: &[u8]) -> ObjectId {
        if let Some(root) = self.files.borrow().get(bytes) {
            return *root;
        }
        let policy = ConstructionPolicy::frozen_default();
        let root = Timing::disabled("test.file", |scope| {
            construct_bytes(
                policy,
                &policy.capacities(),
                bytes,
                &mut Sink(self),
                scope.child("file"),
            )
        })
        .0
        .expect("file bytes")
        .root;
        self.files.borrow_mut().insert(bytes.to_vec(), root);
        root
    }

    /// Another root of the same bytes: ten of them were written by an edit.
    fn edited(&self, bytes: &[u8]) -> ObjectId {
        let at = bytes.len() / 2;
        let short = [&bytes[..at], &bytes[at + 10..]].concat();
        let mut parts = Parts::new();
        parts.push(bytes[at..at + 10].to_vec());
        let edits = Edits::new(short.len() as u64, vec![Edit::insert(at as u64, 10)]);
        let policy = ConstructionPolicy::frozen_default();
        let request = EditRequest {
            root: self.file(&short),
            edits: &edits.expect("edit"),
            source: &parts,
        };
        let root = Timing::disabled("test.edit", |scope| {
            let (sink, scope) = (&mut Sink(self), scope.child("edit"));
            apply_edits(policy, &policy.capacities(), self, request, sink, scope)
        })
        .0
        .expect("edited bytes")
        .root;
        assert_ne!(root, self.file(bytes));
        root
    }
}

impl AuthenticatedObjects for Store {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demands.set(self.demands.get() + 1);
        self.total.set(self.total.get() + ids.len() as u64);
        let objects = self.objects.borrow();
        let mut reads = self.reads.borrow_mut();
        ids.iter()
            .map(|id| {
                *reads.entry(*id).or_default() += 1;
                objects.get(id).cloned().ok_or(ContentError::MissingObject)
            })
            .collect()
    }

    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        if !self.lengths.get() {
            return Ok(None);
        }
        self.demands.set(self.demands.get() + 1);
        let objects = self.objects.borrow();
        Ok(ids.iter().map(|id| Some(objects.get(id)?.len())).collect())
    }
}

pub struct Sink<'s>(pub &'s Store);

impl FinalizedConsumer for Sink<'_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let parts = object.into_parts();
        self.0
            .objects
            .borrow_mut()
            .insert(parts.id, parts.canonical);
        Ok(())
    }
}

/// The stamp's records, held in memory.
#[derive(Default)]
pub struct Records(BTreeMap<EditRecordKey, Vec<u8>>);

impl Records {
    fn window(&self, kind: u32, after: Option<[u8; 32]>) -> impl Iterator<Item = [u8; 32]> + '_ {
        let start = EditRecordKey {
            kind,
            key: after.unwrap_or([0; 32]),
        };
        self.0
            .range(start..)
            .map(|(key, _)| *key)
            .take_while(move |key| key.kind == kind)
            .filter(move |key| Some(key.key) != after)
            .map(|key| key.key)
    }
}

impl IndexedEditBacking for Records {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        Ok(self.0.get(&key).cloned())
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        for (index, change) in changes.iter().enumerate() {
            let actual = self.0.get(&change.key);
            let matches = match &change.expected {
                EditRecordExpected::Missing => actual.is_none(),
                EditRecordExpected::ExactBytes(bytes) => actual == Some(bytes),
            };
            if !matches {
                return Ok(EditRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual: actual.cloned(),
                });
            }
        }
        for change in changes {
            match change.value {
                Some(value) => self.0.insert(change.key, value),
                None => self.0.remove(&change.key),
            };
        }
        Ok(EditRecordApply::Applied)
    }

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        Ok(self.window(kind, after).take(64).collect())
    }
}

pub const ROOT: u64 = 1;
/// The merge clock; a later mtime is future-skewed.
pub const NOW: (i64, u32) = (2_000_000, 0);

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Directory,
    File(Vec<u8>),
    Symlink(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub body: Body,
    pub mtime: (i64, u32),
    pub mode: u32,
    pub root_form: bool,
    /// The same bytes under another root ([`Store::edited`]).
    pub edited: bool,
}

impl Node {
    pub fn directory() -> Self {
        Self {
            body: Body::Directory,
            mtime: (1_000, 0),
            mode: 0o755,
            root_form: false,
            edited: false,
        }
    }

    pub fn file(bytes: &[u8], mtime: i64) -> Self {
        Self {
            body: Body::File(bytes.to_vec()),
            mtime: (mtime, 7),
            mode: 0o644,
            root_form: false,
            edited: false,
        }
    }

    pub fn symlink(target: &[u8], mtime: i64) -> Self {
        Self {
            body: Body::Symlink(target.to_vec()),
            mtime: (mtime, 0),
            mode: 0o777,
            root_form: false,
            edited: false,
        }
    }

    fn kind(&self) -> InodeKind {
        match self.body {
            Body::Directory => InodeKind::Directory,
            Body::File(_) => InodeKind::RegularFile,
            Body::Symlink(_) => InodeKind::Symlink,
        }
    }

    fn value(&self, store: &Store) -> InodeValue {
        let kind = self.kind();
        let content_root = match &self.body {
            Body::Directory => ObjectId::for_bytes(b"branch-time/directory"),
            Body::File(bytes) if self.edited => store.edited(bytes),
            Body::File(bytes) => store.file(bytes),
            Body::Symlink(target) => emit_symlink(
                &mut FilesystemObjects::new(store, &mut Sink(store)),
                SymlinkTarget::new(target.clone()).expect("target"),
            )
            .expect("symlink"),
        };
        let portable = PortableMetadata {
            mode: self.mode,
            mtime_seconds: self.mtime.0,
            mtime_nanoseconds: self.mtime.1,
        };
        let metadata_root = if self.root_form {
            InodeMetadata::Root(
                portable_root(
                    store,
                    &mut FilesystemObjects::new(store, &mut Sink(store)),
                    kind,
                    portable,
                    None,
                )
                .expect("metadata root"),
            )
        } else {
            InodeMetadata::Inline(portable)
        };
        InodeValue {
            kind,
            namespace_ref_count: 0,
            content_root,
            metadata_root,
        }
    }
}

/// A tree: paths (`""` is the root) bound to serials, and each serial's node.
#[derive(Clone)]
pub struct Model {
    pub paths: BTreeMap<String, u64>,
    pub nodes: BTreeMap<u64, Node>,
}

fn split(path: &str) -> Option<(&str, &str)> {
    if path.is_empty() {
        return None;
    }
    Some(path.rsplit_once('/').unwrap_or(("", path)))
}

impl Model {
    pub fn new() -> Self {
        Self {
            paths: BTreeMap::from([(String::new(), ROOT)]),
            nodes: BTreeMap::from([(ROOT, Node::directory())]),
        }
    }

    pub fn add(&mut self, path: &str, serial: u64, node: Node) {
        assert!(self.paths.insert(path.to_owned(), serial).is_none());
        self.nodes.insert(serial, node);
    }

    /// Binds one more path to a serial that already has a node.
    pub fn add_link(&mut self, path: &str, serial: u64) {
        assert!(self.paths.insert(path.to_owned(), serial).is_none());
    }

    fn links(&self, serial: u64) -> usize {
        self.paths
            .values()
            .filter(|bound| **bound == serial)
            .count()
    }

    /// Unbinds one path; a serial left without a path goes.
    pub fn unbind(&mut self, path: &str) {
        let serial = self.paths.remove(path).expect("bound path");
        if self.links(serial) == 0 {
            self.nodes.remove(&serial);
        }
    }

    pub fn paths_where(&self, keep: impl Fn(&Node) -> bool) -> Vec<String> {
        self.paths
            .iter()
            .filter(|(_, serial)| keep(&self.nodes[serial]))
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn build(&self, store: &Store) -> FilesystemRootId {
        let mut listings: BTreeMap<u64, BTreeMap<PathName, Option<u64>>> = BTreeMap::new();
        for (path, serial) in &self.paths {
            if self.nodes[serial].body == Body::Directory {
                listings.entry(*serial).or_default();
            }
            if let Some((parent, name)) = split(path) {
                listings
                    .entry(self.paths[parent])
                    .or_default()
                    .insert(PathName::new(name).expect("name"), Some(*serial));
            }
        }
        let directories: Vec<DirectoryUpdate> = listings
            .into_iter()
            .map(|(parent, names)| DirectoryUpdate {
                parent,
                changes: names.into_iter().collect(),
            })
            .collect();
        let inodes: Vec<InodeUpdate> = self
            .nodes
            .iter()
            .map(|(serial, node)| InodeUpdate {
                serial: *serial,
                value: node.value(store),
            })
            .collect();
        let new_inodes: Vec<u64> = self.nodes.keys().copied().collect();
        let input = FilesystemInput {
            base: None,
            scope: scope_for_seed([0x5A; 32]),
            root_serial: ROOT,
            directories: &directories,
            inodes: &inodes,
            new_inodes: &new_inodes,
            resources: FilesystemResources::default(),
        };
        build_filesystem(
            &mut FilesystemObjects::new(store, &mut Sink(store)),
            &input,
            None,
        )
        .expect("built tree")
        .root
    }
}

/// splitmix64: the same cases on every run.
pub struct Rng(pub u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }
}

pub const DIRECTORIES: [&str; 6] = [
    "src",
    "src/lib",
    "docs",
    "node_modules",
    "node_modules/pkg",
    "build",
];
/// A small pool, so the two sides often write the same bytes.
pub const TEXTS: [&[u8]; 5] = [
    b"alpha\n",
    b"beta\n",
    b"gamma\n",
    b"delta\n",
    b"alpha\nbeta\n",
];

/// The rules the cases stamp with: none, empty, and two that match.
pub fn rule_sets() -> [Option<Rules>; 4] {
    [
        None,
        Some(Rules::of(&[])),
        Some(Rules::of(&["node_modules".to_owned(), "*.o".to_owned()])),
        Some(Rules::of(&["*.txt".to_owned()])),
    ]
}

pub fn take(next: &mut u64) -> u64 {
    *next += 1;
    *next
}

/// A new file in a random folder; a derived one is sometimes future-skewed.
fn new_file(model: &mut Model, rng: &mut Rng, next: &mut u64) {
    let serial = take(next);
    let directory = DIRECTORIES[rng.below(DIRECTORIES.len())];
    let name = match rng.below(3) {
        0 => format!("f{serial}.txt"),
        1 => format!("m{serial}.o"),
        _ => format!("x{serial}.js"),
    };
    let skewed = (directory.starts_with("node_modules") || name.ends_with(".o")) && rng.chance(15);
    let mtime = if skewed {
        NOW.0 + 50
    } else {
        1_000 + rng.below(100) as i64
    };
    let mut node = Node::file(rng.pick(&TEXTS).expect("texts"), mtime);
    node.root_form = rng.chance(25);
    model.add(&format!("{directory}/{name}"), serial, node);
}

pub fn base_model(rng: &mut Rng, next: &mut u64) -> Model {
    let mut model = Model::new();
    for directory in DIRECTORIES {
        model.add(directory, take(next), Node::directory());
    }
    for _ in 0..(6 + rng.below(16)) {
        new_file(&mut model, rng, next);
    }
    model.add("docs/link", take(next), Node::symlink(b"../src", 1_000));
    let files = model.paths_where(|node| matches!(node.body, Body::File(_)));
    if let Some(file) = rng.pick(&files) {
        let serial = model.paths[file];
        model.add_link("docs/hard", serial);
    }
    model
}

/// One random change to a side.
pub fn mutate(model: &mut Model, rng: &mut Rng, next: &mut u64) {
    let files = model.paths_where(|node| matches!(node.body, Body::File(_)));
    let leaves = model.paths_where(|node| node.body != Body::Directory);
    match rng.below(11) {
        0 | 1 => {
            if let Some(path) = rng.pick(&files) {
                let serial = model.paths[path];
                let node = model.nodes.get_mut(&serial).expect("node");
                node.body = Body::File(rng.pick(&TEXTS).expect("texts").to_vec());
                node.mtime = (1_500 + rng.below(100) as i64, 0);
            }
        }
        2 => {
            if let Some(path) = rng.pick(&leaves) {
                let serial = model.paths[path];
                model.nodes.get_mut(&serial).expect("node").mtime.0 += 1;
            }
        }
        3 => {
            if let Some(path) = rng.pick(&files) {
                let serial = model.paths[path];
                let node = model.nodes.get_mut(&serial).expect("node");
                node.mode = if node.mode == 0o644 { 0o600 } else { 0o644 };
            }
        }
        4 => {
            if let Some(path) = rng.pick(&leaves) {
                let serial = model.paths[path];
                let node = model.nodes.get_mut(&serial).expect("node");
                node.root_form = !node.root_form;
            }
        }
        5 => new_file(model, rng, next),
        6 => {
            if let Some(path) = rng.pick(&leaves) {
                model.unbind(path);
            }
        }
        7 => {
            // Another kind at the same serial.
            if let Some(path) = rng.pick(&leaves) {
                let serial = model.paths[path];
                if model.links(serial) == 1 {
                    let node = model.nodes.get_mut(&serial).expect("node");
                    *node = match node.body {
                        Body::File(_) => Node::symlink(b"elsewhere", node.mtime.0),
                        _ => Node::file(b"was a link\n", node.mtime.0),
                    };
                }
            }
        }
        8 => {
            if let Some(path) = rng.pick(&files) {
                let serial = model.paths[path];
                let directory = DIRECTORIES[rng.below(DIRECTORIES.len())];
                model.add_link(&format!("{directory}/l{}", take(next)), serial);
            }
        }
        9 => {
            // Rename over another file.
            if let (Some(from), Some(to)) = (rng.pick(&files), rng.pick(&files)) {
                let (from, to) = (from.clone(), to.clone());
                let serial = model.paths[&from];
                if from != to && model.paths[&to] != serial {
                    model.unbind(&to);
                    model.paths.remove(&from);
                    model.add_link(&to, serial);
                }
            }
        }
        _ => {
            if let Some(path) = rng.pick(&leaves) {
                let path = path.clone();
                let serial = model.paths.remove(&path).expect("bound");
                let directory = DIRECTORIES[rng.below(DIRECTORIES.len())];
                model.add_link(&format!("{directory}/moved{}", take(next)), serial);
            }
        }
    }
}

/// The three-way merge of `ours` and `theirs`, as a Branch merge makes it.
pub fn merged(
    store: &Store,
    base: FilesystemRootId,
    ours: FilesystemRootId,
    theirs: FilesystemRootId,
    next: &mut u64,
) -> ContentResult<FilesystemRootId> {
    let policy = ConstructionPolicy::frozen_default();
    let capacities = policy.capacities();
    let input = MergeInput {
        base,
        ours,
        theirs,
        labels: ["ours", "theirs"],
        rules_from: RulesFrom::Ours,
        reuse_rules: None,
        policy,
        capacities: &capacities,
        hints: None,
        decide_from: WalkSide::Ours,
        bound: None,
    };
    let mut fresh = || -> ContentResult<u64> { Ok(take(next)) };
    Timing::disabled("test.merge", |timing| {
        merge_roots(store, &mut Sink(store), &input, &mut fresh, None, timing)
    })
    .0
    .map(|outcome| outcome.root)
}

/// The stamp's three outputs: root, content changed, stamped time.
pub type Stamped = (FilesystemRootId, bool, (i64, u32));

/// `stamp_branch_merge` of a divergent merge onto `ours`.
pub fn stamped(store: &Store, roots: [FilesystemRootId; 4], derived: Option<&Rules>) -> Stamped {
    stamped_with_hints(store, roots, derived, None)
}

pub fn stamped_with_hints(
    store: &Store,
    roots: [FilesystemRootId; 4],
    derived: Option<&Rules>,
    hints: Option<&dyn layerfs_content::compare::BindingHints>,
) -> Stamped {
    let [base, ours, theirs, result] = roots;
    let mut records = Records::default();
    let time = Timing::disabled("test.stamp", |timing| {
        stamp_branch_merge(
            store,
            &mut Sink(store),
            ours,
            result,
            NOW,
            Some(MergeTimeContext {
                base,
                theirs,
                derived,
                hints,
            }),
            &mut records,
            timing,
        )
    })
    .0
    .expect("stamped");
    (time.root, time.content_changed, time.stamped_time)
}
