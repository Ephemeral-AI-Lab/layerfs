//! Walking either side gives one merge (piece 1 of the merge-transactions
//! spec: walk the side that changed less).
//!
//! `MergeInput::decide_from` names the side whose changes from the base a
//! merge walks; the result is built on the other side's tree. Every case here
//! is merged twice, once walking ours (today's `branch merge`) and once
//! walking theirs, with records, and the time phase stamps each result as
//! `branch merge` does. The two must agree on the logical tree before and
//! after the time phase (paths, kinds, bytes, symlink targets, modes, mtimes,
//! the stored form of each metadata, hard-link groups by path), on the
//! conflicts and `.lww` decisions in order, on the conflicted files' verdicts
//! and on the rules loaded. Root ids and serial numbers may differ (owner,
//! 2026-12-17): tree pages follow the update path, and fresh serials follow
//! the walk. Each case also runs mirrored, so the change that matters is on
//! ours in one run and on theirs in the other.

#[path = "merge_walk_side/generated.rs"]
mod generated;
#[path = "merge_walk_side/places.rs"]
mod places;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use layerfs_content::compare::{name_from_hints, BindingHints, NamingWork};
use layerfs_content::filesystem::tree::attribute::patch::visit_keys;
use layerfs_content::filesystem::tree::attribute::{
    build_attribute_tree, decode_attribute_page, emit_value, read_portable, read_value,
    AttributeEntry, AttributeKey, AttributePage, AttributeReadWork, PortableMetadata,
};
use layerfs_content::filesystem::tree::entries::{locate, TreeTable};
use layerfs_content::filesystem::{scope_for_seed, FilesystemRootId, SymlinkTarget};
use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::merge::{
    merge_roots, stamp_branch_merge, ConflictKind, LoadedRules, MergeInput, MergeOutcome,
    MergeTimeContext, RulesFrom, Side, WalkSide,
};
use layerfs_content::{
    build_filesystem, construct_bytes, read_all, update_filesystem, AuthenticatedObjects,
    ConstructionPolicy, ContentError, ContentResult, DirectoryUpdate, EditRecordApply,
    EditRecordChange, EditRecordExpected, EditRecordKey, FilesystemInput, FilesystemObjects,
    FilesystemRead, FilesystemResources, FinalizedConsumer, FinalizedObject, IndexedEditBacking,
    InodeUpdate, ObjectId, PathName,
};
use layerfs_telemetry::timer::Timing;

const ROOT: u64 = 1;
const POLICY: ConstructionPolicy = ConstructionPolicy::frozen_default();
/// Another small-file cutoff: a file between the two is one object under
/// it and chunks under [`POLICY`].
const WIDER: ConstructionPolicy =
    ConstructionPolicy::new(2 * POLICY.small_file_threshold_bytes(), 0, 0);
/// The merge clock of every time phase here.
const TIME: (i64, u32) = (2_000_000_000, 0);
/// A message only a walk-side difference panics with.
const DIFFERS: &str = "walking theirs changed the merge";

/// Every object any tree or merge of one case emitted, how often some of
/// them were asked for, and the [`dump`] of each root already shown: a root
/// names its tree, and objects are only added.
#[derive(Clone, Default)]
struct Pool(
    Rc<RefCell<BTreeMap<ObjectId, Vec<u8>>>>,
    Rc<Cell<u64>>,
    Rc<RefCell<BTreeMap<FilesystemRootId, Rc<Vec<String>>>>>,
);

impl AuthenticatedObjects for Pool {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.1.set(self.1.get() + 1);
        let objects = self.0.borrow();
        ids.iter()
            .map(|id| objects.get(id).cloned().ok_or(ContentError::MissingObject))
            .collect()
    }
}

impl FinalizedConsumer for Pool {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let parts = object.into_parts();
        self.0.borrow_mut().insert(parts.id, parts.canonical);
        Ok(())
    }
}

/// One operation's records in memory, counting the jobs a Store would run.
#[derive(Default)]
struct Records {
    rows: BTreeMap<EditRecordKey, Vec<u8>>,
    /// Jobs asked of the records: on PostgreSQL, one transaction each.
    jobs: u64,
    /// Records written, inserted or replaced.
    written: u64,
    /// Records written, by kind.
    kinds: BTreeMap<u32, u64>,
}

impl Records {
    /// Merge records (kinds `0x4D47_xxxx`) written by a merge's first walk
    /// and by a walk of ours after it, whose kinds are offset by `1 << 8`.
    fn by_attempt(&self) -> [u64; 2] {
        let mut out = [0; 2];
        for (kind, count) in &self.kinds {
            let attempt = ((kind >> 8) & 0xFF) as usize;
            if kind >> 16 == 0x4D47 && attempt < 2 {
                out[attempt] += count;
            }
        }
        out
    }

    fn window(&self, kind: u32, after: Option<[u8; 32]>) -> Vec<[u8; 32]> {
        let start = EditRecordKey {
            kind,
            key: after.unwrap_or([0; 32]),
        };
        self.rows
            .range(start..)
            .map(|(key, _)| *key)
            .take_while(|key| key.kind == kind)
            .filter(|key| Some(key.key) != after)
            .take(64)
            .map(|key| key.key)
            .collect()
    }
}

impl IndexedEditBacking for Records {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.jobs += 1;
        Ok(self.rows.get(&key).cloned())
    }

    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.jobs += 1;
        Ok(keys.iter().map(|key| self.rows.get(key).cloned()).collect())
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.jobs += 1;
        for (index, change) in changes.iter().enumerate() {
            let actual = self.rows.get(&change.key);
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
                Some(value) => {
                    self.written += 1;
                    *self.kinds.entry(change.key.kind).or_default() += 1;
                    self.rows.insert(change.key, value);
                }
                None => {
                    self.rows.remove(&change.key);
                }
            }
        }
        Ok(EditRecordApply::Applied)
    }

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.jobs += 1;
        Ok(self.window(kind, after))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Body {
    Dir,
    File(Vec<u8>),
    /// A file built under [`WIDER`]: the same bytes may have another root.
    Wider(Vec<u8>),
    Link(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
struct Node {
    body: Body,
    mode: u32,
    mtime: i64,
    /// Metadata stored as a root (#360) instead of inline.
    root_form: bool,
    /// Opaque attributes `user.<name>` by name; any puts the metadata in
    /// root form (#1395).
    attributes: BTreeMap<String, String>,
}

/// A tree by serial: what each serial holds and what each directory binds.
#[derive(Clone)]
struct Model {
    nodes: BTreeMap<u64, Node>,
    dirs: BTreeMap<u64, BTreeMap<String, u64>>,
    next: u64,
    clock: i64,
}

fn split(path: &str) -> (&str, &str) {
    let at = path.rfind('/').expect("absolute path");
    (if at == 0 { "/" } else { &path[..at] }, &path[at + 1..])
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

impl Model {
    fn new() -> Self {
        let mut model = Self {
            nodes: BTreeMap::new(),
            dirs: BTreeMap::new(),
            next: ROOT + 1,
            clock: 1_000_000,
        };
        let root = Node {
            body: Body::Dir,
            mode: 0o755,
            mtime: model.clock,
            root_form: false,
            attributes: BTreeMap::new(),
        };
        model.nodes.insert(ROOT, root);
        model.dirs.insert(ROOT, BTreeMap::new());
        model
    }

    /// This tree as one side: its new serials from `next`, times from `clock`.
    fn fork(&self, next: u64, clock: i64) -> Self {
        Self {
            next,
            clock,
            ..self.clone()
        }
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    fn at(&self, path: &str) -> Option<u64> {
        let mut serial = ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            serial = *self.dirs.get(&serial)?.get(name)?;
        }
        Some(serial)
    }

    fn get(&self, path: &str) -> u64 {
        self.at(path).unwrap_or_else(|| panic!("no {path}"))
    }

    fn node(&mut self, path: &str) -> &mut Node {
        let serial = self.get(path);
        self.nodes.get_mut(&serial).expect("node")
    }

    fn bind(&mut self, path: &str, serial: u64) {
        let (parent, name) = split(path);
        let parent = self.get(parent);
        self.dirs
            .get_mut(&parent)
            .expect("directory")
            .insert(name.to_owned(), serial);
    }

    fn add(&mut self, path: &str, body: Body, mode: u32) -> u64 {
        let serial = self.next;
        self.next += 1;
        if body == Body::Dir {
            self.dirs.insert(serial, BTreeMap::new());
        }
        let mtime = self.tick();
        let node = Node {
            body,
            mode,
            mtime,
            root_form: false,
            attributes: BTreeMap::new(),
        };
        self.nodes.insert(serial, node);
        self.bind(path, serial);
        serial
    }

    fn mkdir(&mut self, path: &str) -> &mut Self {
        self.add(path, Body::Dir, 0o755);
        self
    }

    /// Writes a file's bytes, creating it when absent; its mtime moves.
    fn write(&mut self, path: &str, text: &str) -> &mut Self {
        match self.at(path) {
            Some(_) => {
                let mtime = self.tick();
                let node = self.node(path);
                node.body = Body::File(text.as_bytes().to_vec());
                node.mtime = mtime;
            }
            None => {
                self.add(path, Body::File(text.as_bytes().to_vec()), 0o644);
            }
        }
        self
    }

    /// Writes a file's bytes and keeps its mtime.
    fn rewrite(&mut self, path: &str, text: &str) -> &mut Self {
        self.node(path).body = Body::File(text.as_bytes().to_vec());
        self
    }

    fn symlink(&mut self, path: &str, target: &str) -> &mut Self {
        self.add(path, Body::Link(target.as_bytes().to_vec()), 0o777);
        self
    }

    fn retarget(&mut self, path: &str, target: &str) -> &mut Self {
        self.node(path).body = Body::Link(target.as_bytes().to_vec());
        self
    }

    fn rm(&mut self, path: &str) -> &mut Self {
        let (parent, name) = split(path);
        let parent = self.get(parent);
        self.dirs
            .get_mut(&parent)
            .expect("directory")
            .remove(name)
            .unwrap_or_else(|| panic!("no {path}"));
        self
    }

    fn mv(&mut self, from: &str, to: &str) -> &mut Self {
        let serial = self.get(from);
        self.rm(from);
        self.bind(to, serial);
        self
    }

    fn link(&mut self, existing: &str, path: &str) -> &mut Self {
        let serial = self.get(existing);
        self.bind(path, serial);
        self
    }

    fn chmod(&mut self, path: &str, mode: u32) -> &mut Self {
        self.node(path).mode = mode;
        self
    }

    fn touch(&mut self, path: &str) -> &mut Self {
        let mtime = self.tick();
        self.node(path).mtime = mtime;
        self
    }

    fn root_form(&mut self, path: &str) -> &mut Self {
        self.node(path).root_form = true;
        self
    }

    /// Sets the opaque attribute `user.<name>`, or removes it with `None`.
    fn attr(&mut self, path: &str, name: &str, value: Option<&str>) -> &mut Self {
        let attributes = &mut self.node(path).attributes;
        match value {
            Some(value) => attributes.insert(name.to_owned(), value.to_owned()),
            None => attributes.remove(name),
        };
        self
    }

    fn reachable(&self) -> BTreeSet<u64> {
        let mut seen = BTreeSet::from([ROOT]);
        let mut stack = vec![ROOT];
        while let Some(dir) = stack.pop() {
            for child in self.dirs[&dir].values() {
                if seen.insert(*child) && self.dirs.contains_key(child) {
                    stack.push(*child);
                }
            }
        }
        seen
    }

    /// Every bound path with its serial, parents first.
    fn paths(&self) -> Vec<(String, u64)> {
        let mut out = vec![("/".to_owned(), ROOT)];
        let mut at = 0;
        while at < out.len() {
            let (path, serial) = out[at].clone();
            if let Some(names) = self.dirs.get(&serial) {
                for (name, child) in names {
                    out.push((join(&path, name), *child));
                }
            }
            at += 1;
        }
        out
    }
}

fn metadata(pool: &Pool, kind: InodeKind, node: &Node) -> InodeMetadata {
    let portable = PortableMetadata {
        mode: node.mode,
        mtime_seconds: node.mtime,
        mtime_nanoseconds: 0,
    };
    if !node.root_form && node.attributes.is_empty() {
        return InodeMetadata::Inline(portable);
    }
    let mut sink = pool.clone();
    let mut objects = FilesystemObjects::new(pool, &mut sink);
    let (mode, mtime) = (
        portable.mode_bytes(kind).expect("mode"),
        portable.mtime_bytes().expect("mtime"),
    );
    let fields = [
        ("portable", "mode", &mode[..]),
        ("portable", "mtime", &mtime[..]),
    ]
    .into_iter()
    .chain(
        node.attributes
            .iter()
            .map(|(name, value)| ("user", name.as_str(), value.as_bytes())),
    );
    let entries: Vec<ContentResult<AttributeEntry>> = fields
        .map(|(domain, name, value)| {
            Ok(AttributeEntry {
                key: AttributeKey::new(domain.to_owned(), name.as_bytes().to_vec())?,
                value_root: emit_value(&mut objects, value)?,
            })
        })
        .collect();
    let (root, _) = build_attribute_tree(&mut objects, entries.into_iter()).expect("metadata root");
    InodeMetadata::Root(root)
}

fn value(pool: &Pool, node: &Node, listing: Option<ObjectId>) -> InodeValue {
    let mut sink = pool.clone();
    let (kind, content_root) = match &node.body {
        Body::Dir => (
            InodeKind::Directory,
            listing.unwrap_or_else(|| ObjectId::from_bytes(&[0; 32]).expect("id")),
        ),
        Body::File(bytes) | Body::Wider(bytes) => {
            let policy = match &node.body {
                Body::Wider(_) => WIDER,
                _ => POLICY,
            };
            let file = Timing::disabled("file", |timing| {
                construct_bytes(
                    policy,
                    &policy.capacities(),
                    bytes,
                    &mut sink,
                    timing.child("file"),
                )
            })
            .0
            .expect("file");
            (InodeKind::RegularFile, file.root)
        }
        Body::Link(target) => {
            let object = SymlinkTarget::new(target.clone())
                .and_then(|target| target.finalize())
                .expect("symlink");
            let id = object.id();
            sink.accept(object).expect("symlink object");
            (InodeKind::Symlink, id)
        }
    };
    InodeValue {
        kind,
        namespace_ref_count: 1,
        content_root,
        metadata_root: metadata(pool, kind, node),
    }
}

/// Builds `model`: a whole tree, or one update of `base`'s tree, as a Save
/// writes one.
fn tree(pool: &Pool, model: &Model, base: Option<(&Model, FilesystemRootId)>) -> FilesystemRootId {
    let reach = model.reachable();
    let base_reach = base.map(|(base, _)| base.reachable()).unwrap_or_default();
    let mut stored = base.map(|(_, root)| FilesystemRead::new(pool, root).expect("base reader"));
    let mut directories = Vec::new();
    for (dir, names) in &model.dirs {
        if !reach.contains(dir) {
            continue;
        }
        let mut changes: BTreeMap<PathName, Option<u64>> = BTreeMap::new();
        let name = |name: &str| PathName::new(name).expect("name");
        match base {
            Some((base, _)) if base_reach.contains(dir) => {
                let old = &base.dirs[dir];
                for (key, serial) in names {
                    if old.get(key) != Some(serial) {
                        changes.insert(name(key), Some(*serial));
                    }
                }
                for key in old.keys() {
                    if !names.contains_key(key) {
                        changes.insert(name(key), None);
                    }
                }
                if changes.is_empty() {
                    continue;
                }
            }
            _ => {
                for (key, serial) in names {
                    changes.insert(name(key), Some(*serial));
                }
            }
        }
        directories.push(DirectoryUpdate {
            parent: *dir,
            changes: changes.into_iter().collect(),
        });
    }
    let mut inodes = Vec::new();
    let mut new = Vec::new();
    for serial in &reach {
        let node = &model.nodes[serial];
        let old = base
            .filter(|_| base_reach.contains(serial))
            .map(|(base, _)| &base.nodes[serial]);
        if old == Some(node) {
            continue;
        }
        if old.is_none() {
            new.push(*serial);
        }
        let listing = match (&mut stored, old) {
            (Some(read), Some(_)) if node.body == Body::Dir => Some(
                read.lookup_inodes(&[*serial]).expect("base value")[0]
                    .expect("base inode")
                    .content_root,
            ),
            _ => None,
        };
        inodes.push(InodeUpdate {
            serial: *serial,
            value: value(pool, node, listing),
        });
    }
    let input = FilesystemInput {
        base: base.map(|(_, root)| root),
        scope: scope_for_seed([0x5a; 32]),
        root_serial: ROOT,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new,
        // The trees are only what is merged: a large one orders its reference
        // counts in memory, not in runs on disk.
        resources: FilesystemResources {
            maximum_pending_records: 1 << 20,
            ..FilesystemResources::default()
        },
    };
    let mut sink = pool.clone();
    let mut objects = FilesystemObjects::new(pool, &mut sink);
    let built = match base {
        None => build_filesystem(&mut objects, &input, None),
        Some(_) => update_filesystem(&mut objects, &input, None),
    };
    built.expect("tree").root
}

/// The base, ours and theirs roots of three models.
fn roots(pool: &Pool, base: &Model, ours: &Model, theirs: &Model) -> [FilesystemRootId; 3] {
    let base_root = tree(pool, base, None);
    [
        base_root,
        tree(pool, ours, Some((base, base_root))),
        tree(pool, theirs, Some((base, base_root))),
    ]
}

/// Every path of a tree with the serial bound there, sorted.
fn entries(read: &mut FilesystemRead<'_>) -> Vec<(String, u64)> {
    let entries = valued_entries(read).into_iter();
    entries.map(|(path, serial, _)| (path, serial)).collect()
}

/// [`entries`] with each inode's value, one demand for those of a listing.
fn valued_entries(read: &mut FilesystemRead<'_>) -> Vec<(String, u64, InodeValue)> {
    let mut entries = Vec::new();
    let root = read.resolve_inode(ROOT).expect("inode").value;
    let mut stack = vec![("/".to_owned(), ROOT, root)];
    while let Some((path, serial, value)) = stack.pop() {
        if value.kind == InodeKind::Directory {
            let mut after: Option<PathName> = None;
            loop {
                let page = read
                    .list_inode(serial, after.as_ref(), 256, 1 << 20)
                    .expect("listing");
                let serials: Vec<u64> = page.entries.iter().map(|(_, child)| *child).collect();
                let values = read.lookup_inodes(&serials).expect("inodes");
                for ((name, child), value) in page.entries.iter().zip(values) {
                    let value = value.expect("inode");
                    stack.push((join(&path, name.as_str()), *child, value));
                }
                match page.continuation {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        entries.push((path, serial, value));
    }
    entries.sort_by(|(a, ..), (b, ..)| a.cmp(b));
    entries
}

/// One line per path of a tree, sorted: kind, mode, mtime, metadata form,
/// bytes or target, and the first path of a file's hard-link group.
fn dump(pool: &Pool, root: FilesystemRootId) -> Rc<Vec<String>> {
    let shown = pool.2.borrow().get(&root).cloned();
    shown.unwrap_or_else(|| {
        let lines = Rc::new(read_dump(pool, root));
        pool.2.borrow_mut().insert(root, lines.clone());
        lines
    })
}

fn read_dump(pool: &Pool, root: FilesystemRootId) -> Vec<String> {
    let mut read = FilesystemRead::new(pool, root).expect("reader");
    let entries = valued_entries(&mut read);
    let mut groups: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for (path, serial, _) in &entries {
        groups.entry(*serial).or_default().insert(path.clone());
    }
    entries
        .iter()
        .map(|(path, serial, value)| {
            let portable = read_portable(
                pool,
                value.metadata_root,
                value.kind,
                &mut AttributeReadWork::default(),
            )
            .expect("metadata");
            let form = match value.metadata_root {
                InodeMetadata::Inline(_) => "inline",
                InodeMetadata::Root(_) => "root",
            };
            let mut attributes = String::new();
            if let InodeMetadata::Root(root) = value.metadata_root {
                visit_keys(pool, root, |key, stored| {
                    if !key.is_portable() {
                        let bytes = read_value(pool, *stored, 64)?;
                        attributes += &format!(
                            " {}.{}={}",
                            key.domain(),
                            String::from_utf8_lossy(key.key()),
                            String::from_utf8_lossy(&bytes)
                        );
                    }
                    Ok(())
                })
                .expect("attributes");
            }
            let body = match value.kind {
                InodeKind::Directory => String::new(),
                InodeKind::RegularFile => {
                    let mut bytes = Vec::new();
                    Timing::disabled("read", |timing| {
                        read_all(pool, value.content_root, &mut bytes, timing.child("read"))
                    })
                    .0
                    .expect("bytes");
                    format!("{:?}", String::from_utf8_lossy(&bytes))
                }
                InodeKind::Symlink => {
                    let canonical = pool.read_canonical(value.content_root).expect("target");
                    let target = SymlinkTarget::decode(&canonical).expect("target");
                    format!("-> {:?}", String::from_utf8_lossy(target.as_bytes()))
                }
            };
            let group = &groups[serial];
            let link = match group.iter().next() {
                Some(first) if group.len() > 1 => format!(" link={first}"),
                _ => String::new(),
            };
            format!(
                "{path} {:?} {:o} {}.{} {form}{attributes} {body}{link}",
                value.kind, portable.mode, portable.mtime_seconds, portable.mtime_nanoseconds
            )
        })
        .collect()
}

/// One walk's merge and its time phase, as `branch merge` runs them.
struct Walked {
    outcome: MergeOutcome,
    stamped: FilesystemRootId,
    /// The merge's records.
    records: Records,
    /// The time phase's own records.
    time_records: Records,
}

fn merge(
    pool: &Pool,
    [base, ours, theirs]: [FilesystemRootId; 3],
    walk: WalkSide,
    rules_from: RulesFrom,
) -> Result<Walked, String> {
    let capacities = POLICY.capacities();
    let mut next = 1_000_000_u64;
    let mut fresh = || -> ContentResult<u64> {
        next += 1;
        Ok(next - 1)
    };
    let mut records = Records::default();
    let mut sink = pool.clone();
    let input = MergeInput {
        base,
        ours,
        theirs,
        labels: ["ours", "theirs"],
        rules_from,
        reuse_rules: None,
        policy: POLICY,
        capacities: &capacities,
        hints: None,
        decide_from: walk,
        bound: None,
    };
    let outcome = Timing::disabled("merge", |timing| {
        merge_roots(
            pool,
            &mut sink,
            &input,
            &mut fresh,
            Some(&mut records),
            timing,
        )
    })
    .0
    .map_err(|error| format!("merge refused {error:?}"))?;
    let context = MergeTimeContext {
        base,
        theirs,
        derived: outcome.rules.as_ref().map(|loaded| loaded.rules()),
        hints: input.hints,
    };
    let mut time_records = Records::default();
    let stamped = Timing::disabled("time", |timing| {
        stamp_branch_merge(
            pool,
            &mut sink,
            ours,
            outcome.root,
            TIME,
            Some(context),
            &mut time_records,
            timing,
        )
    })
    .0
    .map_err(|error| format!("time phase refused {error:?}"))?
    .root;
    Ok(Walked {
        outcome,
        stamped,
        records,
        time_records,
    })
}

/// Everything a caller sees of one merge, in order.
fn logical(pool: &Pool, walked: &Walked) -> Vec<String> {
    let outcome = &walked.outcome;
    let mut lines = Vec::new();
    lines.extend(
        dump(pool, outcome.root)
            .iter()
            .map(|line| format!("merged {line}")),
    );
    lines.extend(
        dump(pool, walked.stamped)
            .iter()
            .map(|line| format!("stamped {line}")),
    );
    lines.extend(outcome.conflicts.iter().map(|conflict| {
        format!(
            "conflict {} {} {:?}",
            conflict.path,
            conflict.kind.as_str(),
            conflict.hunks
        )
    }));
    lines.extend(
        outcome
            .lww
            .iter()
            .map(|decision| format!("lww {decision:?}")),
    );
    lines.extend(
        outcome
            .verdicts
            .iter()
            .map(|verdict| format!("verdict {verdict:?}")),
    );
    lines.push(format!("rules {:?}", outcome.rules));
    lines
}

/// Merges three roots walking each side and asserts one logical result;
/// returns the side the walk of theirs walked ([`compare`]).
fn same_merge(
    name: &str,
    pool: &Pool,
    roots: [FilesystemRootId; 3],
    rules_from: RulesFrom,
) -> Option<Side> {
    compare(name, pool, roots, rules_from).unwrap_or_else(|failure| panic!("{failure}"))
}

/// The three trees a merge was given.
fn inputs(pool: &Pool, roots: [FilesystemRootId; 3]) -> String {
    ["base", "ours", "theirs"]
        .iter()
        .zip(roots)
        .map(|(side, root)| format!("{side}:\n  {}", dump(pool, root).join("\n  ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merges three roots walking each side: one logical result, or what differs.
/// Returns the side the walk of theirs walked: theirs when it completed,
/// ours when it stopped for a walk of ours; none when both refused.
fn compare(
    name: &str,
    pool: &Pool,
    roots: [FilesystemRootId; 3],
    rules_from: RulesFrom,
) -> Result<Option<Side>, String> {
    let ours = merge(pool, roots, WalkSide::Ours, rules_from);
    let theirs = merge(pool, roots, WalkSide::Theirs, rules_from);
    let (ours, theirs) = match (ours, theirs) {
        (Ok(ours), Ok(theirs)) => (ours, theirs),
        (ours, theirs) => {
            return Err(format!(
                "{name}: {DIFFERS}: walking ours {:?}, walking theirs {:?}\n{}",
                ours.err(),
                theirs.err(),
                inputs(pool, roots)
            ))
        }
    };
    let (left, right) = (logical(pool, &ours), logical(pool, &theirs));
    eprintln!(
        "{name}: walking theirs walked {:?}; root ids equal: merged {} stamped {}; \
         record jobs ours {} theirs {}",
        theirs.outcome.walked,
        ours.outcome.root == theirs.outcome.root,
        ours.stamped == theirs.stamped,
        ours.records.jobs,
        theirs.records.jobs,
    );
    if left != right {
        let only = |a: &[String], b: &[String]| {
            a.iter()
                .filter(|line| !b.contains(line))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n  ")
        };
        return Err(format!(
            "{name}: {DIFFERS}\nwalking ours only:\n  {}\nwalking theirs only:\n  {}\n\
             walking ours:\n  {}\nwalking theirs:\n  {}\n{}",
            only(&left, &right),
            only(&right, &left),
            left.join("\n  "),
            right.join("\n  "),
            inputs(pool, roots),
        ));
    }
    Ok(Some(theirs.outcome.walked))
}

type Change = fn(&mut Model);

/// Asserts the side each walk of theirs walked, direct then mirrored: a
/// case meant to test a walk of theirs must not pass by rerunning.
fn assert_walked(walked: [Option<Side>; 2], expected: [Side; 2]) {
    assert_eq!(
        walked,
        expected.map(Some),
        "sides walked, direct then mirrored"
    );
}

/// Merges `left` as ours with `right` as theirs over `seed`, then mirrored;
/// returns the side each walk of theirs walked, direct then mirrored.
fn check(name: &str, seed: Change, left: Change, right: Change) -> [Option<Side>; 2] {
    check_with(name, seed, left, right, RulesFrom::Ours)
}

fn check_with(
    name: &str,
    seed: Change,
    left: Change,
    right: Change,
    rules_from: RulesFrom,
) -> [Option<Side>; 2] {
    let mut walked = [None; 2];
    for (run, (label, ours_change, theirs_change)) in
        [("", left, right), (" mirrored", right, left)]
            .into_iter()
            .enumerate()
    {
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        walked[run] = same_merge(&format!("{name}{label}"), &pool, roots, rules_from);
    }
    walked
}

/// `/.lww` (`*.gen`, `/rules/**`), folders `a` (`f.txt`, `g.gen`, `n/x.txt`),
/// `b`, `c` and `rules`, top-level text, binary and empty files, the
/// hard-linked `/h1` and `/h2`, and the symlink `/s`.
fn seed(model: &mut Model) {
    model
        .write("/.lww", "*.gen\n/rules/**\n")
        .mkdir("/a")
        .write("/a/f.txt", "1\n2\n3\n4\n5\n")
        .write("/a/g.gen", "g\n")
        .mkdir("/a/n")
        .write("/a/n/x.txt", "x\n")
        .mkdir("/b")
        .write("/b/y.txt", "y\n")
        .mkdir("/c")
        .write("/c/z.txt", "z\n")
        .write("/top.txt", "t\n1\n2\n")
        .write("/h1", "linked\n")
        .link("/h1", "/h2")
        .symlink("/s", "a/f.txt")
        .mkdir("/rules")
        .write("/rules/r.txt", "r\n")
        .write("/bin.dat", "\0bin\n")
        .write("/empty", "");
}

// A1: the path a decision is made and reported at.

#[test]
fn a_moved_file_both_sides_edited_conflicts_at_one_path() {
    let walked = check(
        "moved file, text conflict",
        seed,
        |m| {
            m.mv("/a/f.txt", "/b/f.txt")
                .write("/b/f.txt", "1\n2\nours\n4\n5\n");
        },
        |m| {
            m.write("/a/f.txt", "1\n2\ntheirs\n4\n5\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

#[test]
fn a_moved_file_both_sides_edited_merges() {
    let walked = check(
        "moved file, clean merge",
        seed,
        |m| {
            m.mv("/a/f.txt", "/b/f.txt")
                .write("/b/f.txt", "one\n2\n3\n4\n5\n");
        },
        |m| {
            m.write("/a/f.txt", "1\n2\n3\n4\nfive\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

#[test]
fn a_rule_that_matches_only_the_old_path() {
    let walked = check(
        "moved rule file",
        seed,
        |m| {
            m.mv("/a/g.gen", "/b/g.txt").write("/b/g.txt", "g ours\n");
        },
        |m| {
            m.write("/a/g.gen", "g theirs\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

#[test]
fn a_rule_that_matches_only_the_new_path() {
    let walked = check(
        "file moved under a rule",
        seed,
        |m| {
            m.mv("/a/n/x.txt", "/a/x.gen").write("/a/x.gen", "x ours\n");
        },
        |m| {
            m.write("/a/n/x.txt", "x theirs\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

// Both runs walk ours: the written collision reruns one, the moved folder
// the other. `a_moved_parent_names_a_rule_decided_collision` is the case
// a walk of theirs completes.
#[test]
fn a_moved_parent_names_the_collisions_inside() {
    let walked = check(
        "moved parent",
        seed,
        |m| {
            m.mv("/a", "/m")
                .write("/m/n/x.txt", "x ours\n")
                .write("/m/n/new.txt", "ours\n");
        },
        |m| {
            m.write("/a/n/x.txt", "x theirs\n")
                .write("/a/n/new.txt", "theirs\n");
        },
    );
    assert_walked(walked, [Side::Ours, Side::Ours]);
}

#[test]
fn a_moved_parent_names_a_rule_decided_collision() {
    // `.lww` decides the collision (`*.gen`), so nothing is written there:
    // the direct run's walk of theirs completes and names it on ours'
    // `/m/n/new.gen`; the mirrored run reruns, theirs having moved `/a`.
    let walked = check(
        "moved parent, rule-decided collision",
        seed,
        |m| {
            m.mv("/a", "/m").write("/m/n/new.gen", "ours\n");
        },
        |m| {
            m.write("/a/n/new.gen", "theirs\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Ours]);
}

#[test]
fn modes_changed_on_both_sides_of_a_moved_file() {
    let walked = check(
        "moved file, mode conflict",
        seed,
        |m| {
            m.mv("/c/z.txt", "/b/z.txt").chmod("/b/z.txt", 0o600);
        },
        |m| {
            m.chmod("/c/z.txt", 0o755);
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

// A2 and A3: moves of one folder on both sides.

#[test]
fn a_folder_moved_to_two_places() {
    check(
        "move/move",
        seed,
        |m| {
            m.mv("/a", "/left");
        },
        |m| {
            m.mv("/a", "/right");
        },
    );
}

#[test]
fn crossed_moves_that_would_make_a_cycle() {
    check(
        "move cycle",
        seed,
        |m| {
            m.mv("/a", "/b/a");
        },
        |m| {
            m.mv("/b", "/a/b");
        },
    );
}

// A4: both sides add a folder at one name.

#[test]
fn both_sides_add_a_folder_at_one_name() {
    check(
        "add/add folder",
        seed,
        |m| {
            m.mkdir("/new")
                .chmod("/new", 0o700)
                .write("/new/o.txt", "o\n")
                .write("/new/both.txt", "ours\n");
        },
        |m| {
            m.mkdir("/new")
                .chmod("/new", 0o750)
                .write("/new/t.txt", "t\n")
                .write("/new/both.txt", "theirs\n");
        },
    );
}

#[test]
fn a_changed_folder_replaced_by_a_new_one() {
    check(
        "absorb replaced",
        seed,
        |m| {
            m.write("/c/o.txt", "o\n");
        },
        |m| {
            m.rm("/c")
                .mkdir("/c")
                .chmod("/c", 0o700)
                .write("/c/t.txt", "t\n");
        },
    );
}

// A5: logically equal metadata stored in two forms.

#[test]
fn equal_metadata_in_two_forms() {
    let walked = check(
        "metadata forms",
        seed,
        |m| {
            m.rewrite("/b/y.txt", "y ours\n").root_form("/b/y.txt");
        },
        |m| {
            m.rewrite("/b/y.txt", "y theirs\n");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

// A7: several conflicts at one path.

// Both runs walk ours (ours deleted what theirs edits, and the mirror);
// `a_content_and_a_mode_conflict_at_one_path` is A7 on a completed walk of
// theirs.
#[test]
fn two_conflicts_at_one_path() {
    let walked = check(
        "two conflicts at one path",
        seed,
        |m| {
            m.rm("/top.txt")
                .mv("/a/f.txt", "/top.txt")
                .write("/top.txt", "1\nours\n3\n4\n5\n");
        },
        |m| {
            m.write("/top.txt", "t\ntheirs\n2\n")
                .write("/a/f.txt", "1\ntheirs\n3\n4\n5\n");
        },
    );
    assert_walked(walked, [Side::Ours, Side::Ours]);
}

#[test]
fn a_content_and_a_mode_conflict_at_one_path() {
    let walked = check(
        "content and mode",
        seed,
        |m| {
            m.write("/a/f.txt", "1\n2\nours\n4\n5\n")
                .chmod("/a/f.txt", 0o600);
        },
        |m| {
            m.write("/a/f.txt", "1\n2\ntheirs\n4\n5\n")
                .chmod("/a/f.txt", 0o755);
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Theirs]);
}

/// The kinds of a merge's conflicts, with their paths, in order.
fn conflict_kinds(walked: &Walked) -> Vec<(&str, ConflictKind)> {
    walked
        .outcome
        .conflicts
        .iter()
        .map(|conflict| (conflict.path.as_str(), conflict.kind))
        .collect()
}

/// Both sides edit `/a/f.txt` apart and change its mode apart: today's walk
/// of ours reports `content` then `mode` (the content decision, then the
/// metadata merge, sorted by path only), and a walk of theirs the same.
#[test]
fn a_content_and_a_mode_conflict_keep_todays_order() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/a/f.txt", "1\n2\nours\n4\n5\n")
        .chmod("/a/f.txt", 0o600);
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs
        .write("/a/f.txt", "1\n2\ntheirs\n4\n5\n")
        .chmod("/a/f.txt", 0o755);
    let roots = roots(&pool, &base, &ours, &theirs);
    for walk in [WalkSide::Ours, WalkSide::Theirs] {
        let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
        assert_eq!(
            conflict_kinds(&merged),
            [
                ("/a/f.txt", ConflictKind::Content),
                ("/a/f.txt", ConflictKind::Mode)
            ],
            "walking {walk:?}"
        );
    }
}

/// Past the text bounds both sides' edits conflict `too_large`, and their
/// modes `mode`: today's walk of ours reports them in that order (the
/// content decision, then the metadata merge), and so does a walk of
/// theirs.
#[test]
fn a_too_large_and_a_mode_conflict_keep_todays_order() {
    fn big(tag: &str) -> String {
        format!("{tag}\n{}", "line\n".repeat(2 << 20))
    }
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    base.write("/big.txt", &big("base"));
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/big.txt", &big("ours"))
        .chmod("/big.txt", 0o600);
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs
        .write("/big.txt", &big("theirs"))
        .chmod("/big.txt", 0o755);
    let roots = roots(&pool, &base, &ours, &theirs);
    for walk in [WalkSide::Ours, WalkSide::Theirs] {
        let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
        assert_eq!(
            conflict_kinds(&merged),
            [
                ("/big.txt", ConflictKind::TooLarge),
                ("/big.txt", ConflictKind::Mode)
            ],
            "walking {walk:?}"
        );
        if walk == WalkSide::Theirs {
            assert_eq!(merged.outcome.walked, Side::Theirs);
        }
    }
}

// #1395: opaque attributes merge key by key.

/// [`seed`], with `/a/f.txt` in root form holding the opaque attributes
/// `gone`, `kept`, `ours` and `theirs`; `/b/y.txt` stays inline.
fn seed_attributes(model: &mut Model) {
    seed(model);
    model
        .attr("/a/f.txt", "gone", Some("base"))
        .attr("/a/f.txt", "kept", Some("base"))
        .attr("/a/f.txt", "ours", Some("base"))
        .attr("/a/f.txt", "theirs", Some("base"));
}

/// [`seed_attributes`], with 80 more long attributes on `/a/f.txt`: its
/// tree no longer fits one page, so a merge walks a branch root and several
/// leaves, with keys before, among and after the long ones.
fn seed_many_attributes(model: &mut Model) {
    seed_attributes(model);
    for n in 0..80 {
        let name = format!("pad{n:02}{}", "p".repeat(190));
        model.attr("/a/f.txt", &name, Some("base"));
    }
}

/// Merges `left` as ours with `right` as theirs over [`seed_attributes`],
/// then mirrored, walking each side. Every path must hold what applying
/// ours' change and then theirs' gives (both sides keep `/a/f.txt`'s bytes,
/// so theirs is the decided entry and wins a key changed two ways), with
/// `conflicts` at `/a/f.txt`.
fn merges_as_both_applied(name: &str, left: Change, right: Change, conflicts: &[ConflictKind]) {
    merges_as_both_applied_over(name, seed_attributes, left, right, conflicts);
}

/// [`merges_as_both_applied`] over `seed`.
fn merges_as_both_applied_over(
    name: &str,
    seed: Change,
    left: Change,
    right: Change,
    conflicts: &[ConflictKind],
) {
    check(name, seed, left, right);
    for (label, ours_change, theirs_change) in [("", left, right), (" mirrored", right, left)] {
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let mut both = base.clone();
        ours_change(&mut both);
        theirs_change(&mut both);
        let want = dump(&pool, tree(&pool, &both, None));
        let wanted: Vec<_> = conflicts.iter().map(|kind| ("/a/f.txt", *kind)).collect();
        let roots = roots(&pool, &base, &ours, &theirs);
        for walk in [WalkSide::Ours, WalkSide::Theirs] {
            let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
            let found = dump(&pool, merged.outcome.root);
            assert_eq!(found, want, "{name}{label}, walking {walk:?}");
            assert_eq!(
                conflict_kinds(&merged),
                wanted,
                "{name}{label}, walking {walk:?}"
            );
        }
    }
}

/// Both sides change `/a/f.txt`'s metadata: each side its own attribute and
/// one the same way, ours removes one and theirs changes the mode. Ours adds
/// an attribute to `/b/y.txt`, inline in the base, and theirs changes its
/// mode. Every change is kept, with no conflict.
#[test]
fn attribute_changes_on_both_sides_merge_key_by_key() {
    merges_as_both_applied(
        "attributes key by key",
        |m| {
            m.attr("/a/f.txt", "ours", Some("ours"))
                .attr("/a/f.txt", "gone", None)
                .attr("/a/f.txt", "same", Some("both"))
                .attr("/b/y.txt", "new", Some("ours"));
        },
        |m| {
            m.chmod("/a/f.txt", 0o600)
                .attr("/a/f.txt", "theirs", Some("theirs"))
                .attr("/a/f.txt", "same", Some("both"))
                .chmod("/b/y.txt", 0o600);
        },
        &[],
    );
}

/// Both sides change `/a/f.txt`'s mode and the attribute `kept` two ways;
/// ours removes `gone` and theirs changes it; each side changes its own
/// attribute. `mode` then `attribute` conflict at `/a/f.txt`, the decided
/// entry's (theirs') mode and values are kept, and each side's own change
/// is merged.
#[test]
fn an_attribute_changed_two_ways_conflicts() {
    merges_as_both_applied(
        "attributes two ways",
        |m| {
            m.chmod("/a/f.txt", 0o600)
                .attr("/a/f.txt", "kept", Some("ours"))
                .attr("/a/f.txt", "gone", None)
                .attr("/a/f.txt", "ours", Some("ours"));
        },
        |m| {
            m.chmod("/a/f.txt", 0o755)
                .attr("/a/f.txt", "kept", Some("theirs"))
                .attr("/a/f.txt", "gone", Some("theirs"))
                .attr("/a/f.txt", "theirs", Some("theirs"));
        },
        &[ConflictKind::Mode, ConflictKind::Attribute],
    );
}

/// The changes of [`attribute_changes_on_both_sides_merge_key_by_key`] and
/// one long attribute changed on each side, over a tree rooted at a branch
/// page: every change is kept, with no conflict.
#[test]
fn attribute_changes_across_pages_merge_key_by_key() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed_many_attributes(&mut base);
    let node = base.node("/a/f.txt").clone();
    let InodeMetadata::Root(root) = metadata(&pool, InodeKind::RegularFile, &node) else {
        panic!("/a/f.txt in root form");
    };
    let page = pool.read_canonical(root).expect("root page");
    assert!(matches!(
        decode_attribute_page(&page).expect("page"),
        AttributePage::Branch { .. }
    ));
    merges_as_both_applied_over(
        "attributes across pages",
        seed_many_attributes,
        |m| {
            let name = format!("pad40{}", "p".repeat(190));
            m.attr("/a/f.txt", "ours", Some("ours"))
                .attr("/a/f.txt", "gone", None)
                .attr("/a/f.txt", &name, Some("ours"));
        },
        |m| {
            let name = format!("pad70{}", "p".repeat(190));
            m.chmod("/a/f.txt", 0o600)
                .attr("/a/f.txt", "theirs", Some("theirs"))
                .attr("/a/f.txt", &name, Some("theirs"));
        },
        &[],
    );
}

/// Both sides add one attribute to `/a/f.txt` with different values: an
/// `attribute` conflict, the decided entry's (theirs') value kept, and
/// ours' own addition merged.
#[test]
fn an_attribute_added_two_ways_conflicts() {
    merges_as_both_applied(
        "attribute added two ways",
        |m| {
            m.attr("/a/f.txt", "new", Some("ours"))
                .attr("/a/f.txt", "ours", Some("ours"));
        },
        |m| {
            m.attr("/a/f.txt", "new", Some("theirs"));
        },
        &[ConflictKind::Attribute],
    );
}

/// One side rewrites `/a/f.txt` and changes `kept`; the other changes
/// `kept` another way and `theirs`. The side that rewrote is the decided
/// entry, ours or theirs, so its `kept` is kept with an `attribute`
/// conflict, and the other side's `theirs` is merged.
#[test]
fn the_decided_entry_keeps_its_value_on_either_side() {
    fn rewriter(m: &mut Model) {
        m.rewrite("/a/f.txt", "f rewritten\n")
            .attr("/a/f.txt", "kept", Some("rewriter"));
    }
    fn other(m: &mut Model) {
        m.attr("/a/f.txt", "kept", Some("other"))
            .attr("/a/f.txt", "theirs", Some("other"));
    }
    check("decided entry", seed_attributes, rewriter, other);
    let sides: [(&str, Change, Change); 2] = [
        ("ours decided", rewriter, other),
        ("theirs decided", other, rewriter),
    ];
    for (label, ours_change, theirs_change) in sides {
        let pool = Pool::default();
        let mut base = Model::new();
        seed_attributes(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        for walk in [WalkSide::Ours, WalkSide::Theirs] {
            let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
            let found = dump(&pool, merged.outcome.root);
            let line = found
                .iter()
                .find(|line| line.starts_with("/a/f.txt "))
                .expect("/a/f.txt");
            for wanted in [" user.kept=rewriter", " user.theirs=other"] {
                assert!(line.contains(wanted), "{label}, walking {walk:?}: {line}");
            }
            assert_eq!(
                conflict_kinds(&merged),
                [("/a/f.txt", ConflictKind::Attribute)],
                "{label}, walking {walk:?}"
            );
        }
    }
}

/// Both sides change the folder `/a`'s attribute `kept` two ways and each
/// adds its own: a folder reports no `attribute` conflict, as it reports
/// no `mode` one, keeps one side's `kept` and merges both own attributes.
#[test]
fn a_folder_attribute_changed_two_ways_is_no_conflict() {
    fn folder(m: &mut Model) {
        seed(m);
        m.attr("/a", "kept", Some("base"));
    }
    fn left(m: &mut Model) {
        m.attr("/a", "kept", Some("ours"))
            .attr("/a", "ours", Some("ours"));
    }
    fn right(m: &mut Model) {
        m.attr("/a", "kept", Some("theirs"))
            .attr("/a", "theirs", Some("theirs"));
    }
    check("folder attribute", folder, left, right);
    let pool = Pool::default();
    let mut base = Model::new();
    folder(&mut base);
    let mut ours = base.fork(10_000, 2_000_000);
    left(&mut ours);
    let mut theirs = base.fork(20_000, 3_000_000);
    right(&mut theirs);
    let roots = roots(&pool, &base, &ours, &theirs);
    for walk in [WalkSide::Ours, WalkSide::Theirs] {
        let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
        let found = dump(&pool, merged.outcome.root);
        let line = found
            .iter()
            .find(|line| line.starts_with("/a "))
            .expect("/a");
        for wanted in [" user.ours=ours", " user.theirs=theirs"] {
            assert!(line.contains(wanted), "walking {walk:?}: {line}");
        }
        assert!(
            line.contains(" user.kept=ours") || line.contains(" user.kept=theirs"),
            "walking {walk:?}: {line}"
        );
        assert!(conflict_kinds(&merged).is_empty(), "walking {walk:?}");
    }
}

/// Ours renames `/a/f.txt` without changing it; theirs deletes it. Walking
/// theirs, the deletion is one-sided against ours' unchanged value and the
/// renamed file stays, as walking ours resurrects it; mirrored, theirs bound
/// elsewhere what ours deleted, and the walk of theirs walks ours instead.
#[test]
fn a_file_renamed_unchanged_on_one_side_and_deleted_on_the_other() {
    let walked = check(
        "renamed unchanged, deleted",
        seed,
        |m| {
            m.mv("/a/f.txt", "/b/moved.txt");
        },
        |m| {
            m.rm("/a/f.txt");
        },
    );
    assert_walked(walked, [Side::Theirs, Side::Ours]);
}

/// Symlinks both sides retarget or add, and a `.lww` rule that comes from an
/// included file: the rules are loaded from the rules side before either
/// walk, so a walk of theirs matches the included rule as a walk of ours.
#[test]
fn symlinks_and_an_included_rule() {
    fn included(model: &mut Model) {
        seed(model);
        model
            .write("/.lww", "%include .gitignore\n/rules/**\n")
            .write("/.gitignore", "*.gen\n");
    }
    check(
        "symlinks, included rule",
        included,
        |m| {
            m.retarget("/s", "b/y.txt")
                .write("/a/g.gen", "g ours\n")
                .symlink("/c/l", "../top.txt");
        },
        |m| {
            m.retarget("/s", "c/z.txt")
                .write("/a/g.gen", "g theirs\n")
                .symlink("/c/l", "../a/f.txt")
                .write("/.gitignore", "*.gen\n*.log\n");
        },
    );
}

/// `%include ./.gitignore` reads `/.gitignore`. `dir/` over the directory
/// `/dir`, `a//b` below `/a` and `../x` refused the merge with `InvalidPath`;
/// now the first two read a directory and an absent file, and the last is a
/// rule.
#[test]
fn an_include_path_is_normalized_and_an_unnamable_one_is_ignored() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    base.write(
        "/.lww",
        "%include ./.gitignore\n%include ../x\n%include dir/\n%include a//b\n",
    )
    .write("/.gitignore", "*.gen\n")
    .mkdir("/dir");
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/a/g.gen", "g ours\n");
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs.write("/a/g.gen", "g theirs\n");
    let roots = roots(&pool, &base, &ours, &theirs);
    let merged = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
    assert!(conflict_kinds(&merged).is_empty());
    let lww = &merged.outcome.lww;
    assert_eq!(lww.len(), 1);
    assert_eq!(
        (lww[0].path.as_str(), lww[0].rule.as_str()),
        ("/a/g.gen", "*.gen")
    );
}

/// An `%include` path of 100,000 names, past what a call per name has stack
/// for, reads no file when no such path exists: at the root, below a real
/// folder, or below a file (#1684). A real file some folders down still
/// contributes its rules.
#[test]
fn an_include_of_any_depth_loads() {
    let pool = Pool::default();
    let deep = vec!["d"; 100_000].join("/");
    let mut base = Model::new();
    seed(&mut base);
    base.mkdir("/r")
        .mkdir("/r/s")
        .mkdir("/r/s/t")
        .write("/r/s/t/rules", "*.gen\n")
        .write(
            "/.lww",
            &format!(
                "%include {deep}\n%include r/s/{deep}\n%include top.txt/{deep}\n\
                 %include r/s/t/rules\n"
            ),
        );
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/a/g.gen", "g ours\n");
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs.write("/a/g.gen", "g theirs\n");
    let roots = roots(&pool, &base, &ours, &theirs);
    let merged = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
    assert!(conflict_kinds(&merged).is_empty());
    let lww = &merged.outcome.lww;
    assert_eq!(lww.len(), 1);
    assert_eq!(
        (lww[0].path.as_str(), lww[0].rule.as_str()),
        ("/a/g.gen", "*.gen")
    );
}

// The left side of `a_trigger_mid_folder_stops_the_walk_there`.
fn mid_folder_left(model: &mut Model) {
    model
        .write("/c/k.txt", "k ours\n")
        .write("/c/m.txt", "m ours\n")
        .mkdir("/c/n")
        .write("/c/n/o.txt", "o\n");
}

// The right side of `a_trigger_mid_folder_stops_the_walk_there`.
fn mid_folder_right(model: &mut Model) {
    model
        .write("/c/b.txt", "b\n")
        .write("/c/k.txt", "k theirs\n")
        .write("/c/m.txt", "m theirs\n")
        .mkdir("/c/n")
        .write("/c/n/t.txt", "t\n")
        .write("/c/p.txt", "p\n");
}

/// Both sides add files and a folder in `/c`. Walking theirs, `/c/b.txt` is
/// theirs' alone; `/c/k.txt`, written on both sides, is the first case only a
/// walk of ours decides, and the walk stops there: `/c/m.txt` (another
/// written file) and `/c/n` (a folder at a name both bound) after it are not
/// decided. The walk of ours that follows gives today's result and writes
/// the same objects as a walk of ours alone: the stopped walk constructed no
/// merged file.
#[test]
fn a_trigger_mid_folder_stops_the_walk_there() {
    let walked = check(
        "trigger mid folder",
        seed,
        mid_folder_left,
        mid_folder_right,
    );
    assert_walked(walked, [Side::Ours, Side::Ours]);
    let objects = |walk: WalkSide| {
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        mid_folder_left(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        mid_folder_right(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
        assert_eq!(merged.outcome.walked, Side::Ours, "walking {walk:?}");
        let objects: BTreeSet<ObjectId> = pool.0.borrow().keys().copied().collect();
        objects
    };
    assert_eq!(objects(WalkSide::Ours), objects(WalkSide::Theirs));
}

// Cases the review lists as walk-independent today.

#[test]
fn hard_link_replacement_splits_distinct_merges_and_reuses_equal_ones() {
    let pool = Pool::default();
    let mut base = Model::new();
    for path in ["/a", "/b", "/c"] {
        base.write(path, "x\ny\nz\n");
    }
    let mut ours = base.fork(10_000, 3_000_000);
    ours.rm("/a")
        .rm("/b")
        .rm("/c")
        .write("/a", "ours\ny\nz\n")
        .link("/a", "/b")
        .link("/a", "/c");
    let mut theirs = base.fork(20_000, 2_000_000);
    theirs
        .write("/a", "x\ny\na\n")
        .write("/b", "x\ny\nb\n")
        .write("/c", "x\ny\na\n");
    let roots = roots(&pool, &base, &ours, &theirs);
    for side in [WalkSide::Ours, WalkSide::Theirs] {
        let walked = merge(&pool, roots, side, RulesFrom::Ours).unwrap();
        assert!(walked.outcome.conflicts.is_empty());
        let lines = dump(&pool, walked.outcome.root);
        for (path, suffix) in [
            ("/a ", r#""ours\ny\na\n" link=/a"#),
            ("/b ", r#""ours\ny\nb\n""#),
            ("/c ", r#""ours\ny\na\n" link=/a"#),
        ] {
            let line = lines.iter().find(|line| line.starts_with(path)).unwrap();
            assert!(line.ends_with(suffix), "{lines:?}");
        }
    }
}

#[test]
fn hard_links() {
    check(
        "a link added against an edit",
        seed,
        |m| {
            m.link("/h1", "/a/h3");
        },
        |m| {
            m.write("/h1", "edited\n");
        },
    );
    check(
        "links added at one name",
        seed,
        |m| {
            m.link("/h1", "/x");
        },
        |m| {
            m.link("/top.txt", "/x");
        },
    );
    check(
        "a new linked file loses one link",
        seed,
        |m| {
            m.write("/n1", "ours\n").link("/n1", "/a/n2");
        },
        |m| {
            m.write("/n1", "theirs\n");
        },
    );
    check(
        "a link removed against an edit",
        seed,
        |m| {
            m.rm("/h2");
        },
        |m| {
            m.write("/h2", "edited\n");
        },
    );
}

#[test]
fn a_folder_against_a_file() {
    check(
        "folder/file",
        seed,
        |m| {
            m.mkdir("/fx").write("/fx/child", "c\n");
        },
        |m| {
            m.write("/fx", "file\n");
        },
    );
    check(
        "folder replaced by a file",
        seed,
        |m| {
            m.rm("/b").write("/b", "now a file\n");
        },
        |m| {
            m.write("/b/y.txt", "y theirs\n");
        },
    );
}

#[test]
fn deleted_and_moved_folders() {
    check(
        "deleted folder added to",
        seed,
        |m| {
            m.rm("/b");
        },
        |m| {
            m.write("/b/new.txt", "new\n");
        },
    );
    check(
        "moved folder deleted",
        seed,
        |m| {
            m.mv("/b", "/bm");
        },
        |m| {
            m.rm("/b");
        },
    );
    check(
        "moved folder edited inside",
        seed,
        |m| {
            m.mv("/a", "/moved");
        },
        |m| {
            m.write("/a/n/x.txt", "x theirs\n").rm("/a/g.gen");
        },
    );
}

#[test]
fn modify_delete_of_each_kind() {
    check(
        "text",
        seed,
        |m| {
            m.write("/top.txt", "t\n1\n2\n3\n");
        },
        |m| {
            m.rm("/top.txt");
        },
    );
    check(
        "binary",
        seed,
        |m| {
            m.write("/bin.dat", "\0bin2\n");
        },
        |m| {
            m.rm("/bin.dat");
        },
    );
    check(
        "empty",
        seed,
        |m| {
            m.write("/empty", "now\n");
        },
        |m| {
            m.rm("/empty");
        },
    );
    check(
        "symlink",
        seed,
        |m| {
            m.retarget("/s", "b/y.txt");
        },
        |m| {
            m.rm("/s");
        },
    );
    check(
        "rule file",
        seed,
        |m| {
            m.write("/rules/r.txt", "r ours\n");
        },
        |m| {
            m.rm("/rules/r.txt");
        },
    );
}

#[test]
fn rules_from_theirs() {
    check_with(
        "moved rule file, theirs' rules",
        seed,
        |m| {
            m.mv("/a/g.gen", "/b/g.txt").write("/b/g.txt", "g ours\n");
        },
        |m| {
            m.write("/a/g.gen", "g theirs\n").write("/.lww", "*.txt\n");
        },
        RulesFrom::Theirs,
    );
    check_with(
        "both edit a rule file, theirs' rules",
        seed,
        |m| {
            m.write("/rules/r.txt", "r ours\n");
        },
        |m| {
            m.write("/rules/r.txt", "r theirs\n");
        },
        RulesFrom::Theirs,
    );
}

// A path one side changed and the other replaced with a new inode (removed,
// then made again, as `file rm` and `file write --create` do). Every walk
// keeps the change: a walk of the changing side once bound the path to the
// changed serial without writing its record, and the merge refused with
// `invalid record: binding kind` in one argument order.

/// What `path` holds in a merged tree: the dump's kind and body.
fn held(pool: &Pool, root: FilesystemRootId, path: &str) -> Option<String> {
    let prefix = format!("{path} ");
    dump(pool, root)
        .iter()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
}

/// The dump's kind and body of `body`, for [`held`].
fn shown(body: &Body) -> (&'static str, String) {
    match body {
        Body::Dir => ("Directory", String::new()),
        Body::File(bytes) | Body::Wider(bytes) => (
            "RegularFile",
            format!("{:?}", String::from_utf8_lossy(bytes)),
        ),
        Body::Link(target) => (
            "Symlink",
            format!("-> {:?}", String::from_utf8_lossy(target)),
        ),
    }
}

/// Merges `left` as ours with `right` as theirs over [`seed`], then
/// mirrored, walking ours, theirs and the smaller side. Each merge
/// completes with `conflicts` at `path`, and `path` holds `expected` when
/// one is given; the walks agree ([`same_merge`]).
fn replaced(
    name: &str,
    left: Change,
    right: Change,
    path: &str,
    expected: Option<Body>,
    conflicts: &[ConflictKind],
) {
    for (label, ours_change, theirs_change) in [("", left, right), (" mirrored", right, left)] {
        let name = format!("{name}{label}");
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        for walk in [WalkSide::Ours, WalkSide::Theirs, WalkSide::Smaller] {
            let merged = merge(&pool, roots, walk, RulesFrom::Ours)
                .unwrap_or_else(|error| panic!("{name}, walking {walk:?}: {error}"));
            if let Some(body) = &expected {
                let (kind, body) = shown(body);
                let line = held(&pool, merged.outcome.root, path);
                assert!(
                    line.as_deref()
                        .is_some_and(|line| line.starts_with(&format!("{kind} "))
                            && line.ends_with(&format!(" {body}"))),
                    "{name}, walking {walk:?}: {path} holds {line:?}, not {kind} {body}"
                );
            }
            let found: Vec<(&str, ConflictKind)> = conflict_kinds(&merged);
            let wanted: Vec<(&str, ConflictKind)> =
                conflicts.iter().map(|kind| (path, *kind)).collect();
            assert_eq!(found, wanted, "{name}, walking {walk:?}: conflicts");
        }
        same_merge(&name, &pool, roots, RulesFrom::Ours);
    }
}

#[test]
fn an_edited_file_written_again_with_the_base_bytes() {
    replaced(
        "edit, written again",
        |m| {
            m.write("/top.txt", "t\nours\n2\n");
        },
        |m| {
            m.rm("/top.txt").write("/top.txt", "t\n1\n2\n");
        },
        "/top.txt",
        Some(Body::File(b"t\nours\n2\n".to_vec())),
        &[],
    );
}

#[test]
fn an_edited_file_written_again_with_another_edit() {
    replaced(
        "edit, written again edited apart",
        |m| {
            m.write("/a/f.txt", "one\n2\n3\n4\n5\n");
        },
        |m| {
            m.rm("/a/f.txt").write("/a/f.txt", "1\n2\n3\n4\nfive\n");
        },
        "/a/f.txt",
        Some(Body::File(b"one\n2\n3\n4\nfive\n".to_vec())),
        &[],
    );
}

#[test]
fn an_edited_file_written_again_with_a_conflicting_edit() {
    replaced(
        "edit, written again edited alike",
        |m| {
            m.write("/a/f.txt", "1\n2\nours\n4\n5\n");
        },
        |m| {
            m.rm("/a/f.txt").write("/a/f.txt", "1\n2\ntheirs\n4\n5\n");
        },
        "/a/f.txt",
        None,
        &[ConflictKind::Content],
    );
}

#[test]
fn a_retargeted_symlink_made_again_with_the_base_target() {
    replaced(
        "retarget, made again",
        |m| {
            m.retarget("/s", "b/y.txt");
        },
        |m| {
            m.rm("/s").symlink("/s", "a/f.txt");
        },
        "/s",
        Some(Body::Link(b"b/y.txt".to_vec())),
        &[],
    );
}

#[test]
fn a_folder_added_to_made_again_with_the_base_names() {
    replaced(
        "folder added to, made again",
        |m| {
            m.write("/c/o.txt", "o\n");
        },
        |m| {
            m.rm("/c").mkdir("/c").write("/c/z.txt", "z\n");
        },
        "/c/o.txt",
        Some(Body::File(b"o\n".to_vec())),
        &[],
    );
}

#[test]
fn a_linked_file_edited_and_written_again_unlinked() {
    replaced(
        "linked edit, written again",
        |m| {
            m.write("/h1", "edited\n");
        },
        |m| {
            m.rm("/h2").rm("/h1").write("/h1", "linked\n");
        },
        "/h1",
        Some(Body::File(b"edited\n".to_vec())),
        &[],
    );
}

/// Merges as [`replaced`] does, and in the publication lane ([`lane`]);
/// `path` then has `mode` on every walk.
fn replaced_mode(
    name: &str,
    left: Change,
    right: Change,
    (path, mode): (&str, u32),
    expected: Option<Body>,
    conflicts: &[ConflictKind],
) {
    replaced(name, left, right, path, expected, conflicts);
    for (ours_change, theirs_change) in [(left, right), (right, left)] {
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        let hints = Hints::of(&[&base, &theirs]);
        let laned = lane(&pool, roots, &hints, WalkSide::Theirs).expect("lane merge");
        assert_eq!(laned.conflicts.len(), conflicts.len(), "{name}, lane");
        let mut results = vec![laned.root];
        for walk in [WalkSide::Ours, WalkSide::Theirs, WalkSide::Smaller] {
            let merged = merge(&pool, roots, walk, RulesFrom::Ours).expect("merge");
            results.extend([merged.outcome.root, merged.stamped]);
        }
        for (result, root) in results.into_iter().enumerate() {
            let line = held(&pool, root, path).expect("path");
            assert_eq!(
                line.split(' ').nth(1),
                Some(format!("{mode:o}").as_str()),
                "{name}, result {result}: {path} is {line}"
            );
        }
    }
}

// A program saves a file by writing a new one over it, so its inode changes.
// Another Workspace's merge can have given the old one a new time meanwhile.
#[test]
fn a_touched_file_written_again_with_another_mode() {
    replaced_mode(
        "touch, written again with a mode",
        |m| {
            m.touch("/b/y.txt");
        },
        |m| {
            m.rm("/b/y.txt")
                .add("/b/y.txt", Body::File(b"y\n".to_vec()), 0o755);
        },
        ("/b/y.txt", 0o755),
        Some(Body::File(b"y\n".to_vec())),
        &[],
    );
}

#[test]
fn a_file_with_a_new_mode_written_again_with_other_bytes() {
    replaced_mode(
        "chmod, written again",
        |m| {
            m.chmod("/b/y.txt", 0o755);
        },
        |m| {
            m.rm("/b/y.txt").write("/b/y.txt", "y new\n");
        },
        ("/b/y.txt", 0o755),
        Some(Body::File(b"y new\n".to_vec())),
        &[],
    );
}

#[test]
fn a_file_edited_and_written_again_with_another_edit_and_mode() {
    replaced_mode(
        "edit, written again edited apart with a mode",
        |m| {
            m.write("/a/f.txt", "one\n2\n3\n4\n5\n");
        },
        |m| {
            m.rm("/a/f.txt")
                .write("/a/f.txt", "1\n2\n3\n4\nfive\n")
                .chmod("/a/f.txt", 0o755);
        },
        ("/a/f.txt", 0o755),
        Some(Body::File(b"one\n2\n3\n4\nfive\n".to_vec())),
        &[],
    );
}

#[test]
fn a_file_with_a_new_mode_written_again_with_another_mode() {
    replaced(
        "chmod, written again with another mode",
        |m| {
            m.chmod("/b/y.txt", 0o600);
        },
        |m| {
            m.rm("/b/y.txt")
                .add("/b/y.txt", Body::File(b"y\n".to_vec()), 0o755);
        },
        "/b/y.txt",
        Some(Body::File(b"y\n".to_vec())),
        &[ConflictKind::Mode],
    );
}

#[test]
fn a_linked_file_written_again_with_a_mode_leaves_the_other_name() {
    for (path, mode) in [("/h1", 0o755), ("/h2", 0o644)] {
        replaced_mode(
            "linked touch, written again with a mode",
            |m| {
                m.touch("/h1");
            },
            |m| {
                m.rm("/h1")
                    .add("/h1", Body::File(b"linked\n".to_vec()), 0o755);
            },
            (path, mode),
            Some(Body::File(b"linked\n".to_vec())),
            &[],
        );
    }
}

/// The new file has two names; the mode the other side gave the old one goes
/// to the name both sides hold, not to the second.
#[test]
fn a_file_with_a_new_mode_written_again_and_linked() {
    for (path, mode) in [("/b/y.txt", 0o755), ("/b/z.txt", 0o644)] {
        replaced_mode(
            "chmod, written again and linked",
            |m| {
                m.chmod("/b/y.txt", 0o755);
            },
            |m| {
                m.rm("/b/y.txt")
                    .write("/b/y.txt", "y new\n")
                    .link("/b/y.txt", "/b/z.txt");
            },
            (path, mode),
            Some(Body::File(b"y new\n".to_vec())),
            &[],
        );
    }
}

/// splitmix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'v, T>(&mut self, values: &'v [T]) -> Option<&'v T> {
        (!values.is_empty()).then(|| &values[self.below(values.len())])
    }
}

const NAMES: [&str; 8] = ["a", "b", "c", "d.gen", "e", "f.txt", "g", "h"];

fn text(random: &mut Random) -> String {
    (0..5)
        .map(|_| ["x\n", "y\n", "z\n"][random.below(3)])
        .collect()
}

/// Paths of folders and of files in `model`, the root excepted.
fn kinds(model: &Model) -> (Vec<String>, Vec<String>) {
    let (mut dirs, mut files) = (vec!["/".to_owned()], Vec::new());
    for (path, serial) in model.paths().into_iter().skip(1) {
        match model.nodes[&serial].body {
            Body::Dir => dirs.push(path),
            Body::File(_) | Body::Wider(_) => files.push(path),
            Body::Link(_) => {}
        }
    }
    (dirs, files)
}

fn generated_tree(model: &mut Model, random: &mut Random, size: usize) {
    model.write("/.lww", "*.gen\n");
    for _ in 0..size {
        let (dirs, files) = kinds(model);
        let dir = random.pick(&dirs).expect("root").clone();
        let path = join(&dir, NAMES[random.below(NAMES.len())]);
        if model.at(&path).is_some() {
            continue;
        }
        match random.below(10) {
            0..=2 => {
                model.mkdir(&path);
            }
            3 => {
                if let Some(file) = random.pick(&files) {
                    model.link(&file.clone(), &path);
                }
            }
            4 => {
                model.symlink(&path, "a");
            }
            _ => {
                let text = text(random);
                model.write(&path, &text);
            }
        }
    }
}

/// True when `inner` is `outer` or below it.
fn within(inner: &str, outer: &str) -> bool {
    inner == outer || inner.starts_with(&format!("{outer}/"))
}

fn generated_change(model: &mut Model, random: &mut Random, steps: usize) {
    for _ in 0..steps {
        let (dirs, files) = kinds(model);
        let dir = random.pick(&dirs).expect("root").clone();
        let fresh = join(&dir, NAMES[random.below(NAMES.len())]);
        let absent = model.at(&fresh).is_none();
        let file = random.pick(&files).cloned();
        let folder = random.pick(&dirs[1..]).cloned();
        match (random.below(11), file, folder) {
            (0 | 1, Some(file), _) => {
                let mut lines: Vec<String> = match &model.nodes[&model.get(&file)].body {
                    Body::File(bytes) => String::from_utf8_lossy(bytes)
                        .lines()
                        .map(str::to_owned)
                        .collect(),
                    _ => unreachable!("a file"),
                };
                if lines.is_empty() {
                    lines.push(String::new());
                }
                let at = random.below(lines.len());
                lines[at] = ["p", "q"][random.below(2)].to_owned();
                model.write(&file, &(lines.join("\n") + "\n"));
            }
            (2, _, _) if absent => {
                let text = text(random);
                model.write(&fresh, &text);
            }
            (3, Some(file), _) => {
                model.rm(&file);
            }
            (4, _, Some(folder)) => {
                model.rm(&folder);
            }
            (5, Some(file), _) if absent => {
                model.mv(&file, &fresh);
            }
            (6, _, Some(folder)) if absent && !within(&fresh, &folder) => {
                model.mv(&folder, &fresh);
            }
            (7, Some(file), _) => {
                model.chmod(&file, [0o600, 0o755][random.below(2)]);
            }
            (8, _, _) if absent => {
                model.mkdir(&fresh);
            }
            (9, Some(file), _) if absent => {
                model.link(&file, &fresh);
            }
            (10, Some(file), _) => {
                model.touch(&file);
            }
            _ => {}
        }
    }
}

/// Generated shapes: (base entries, steps on ours, steps on theirs). In a
/// small tree with many steps the two sides' changes meet; in a large tree
/// with few steps they mostly stay apart; the third is nearly one-sided.
const SHAPES: [(usize, usize, usize); 3] = [(48, 10, 10), (200, 1, 1), (64, 1, 12)];

#[test]
fn generated_three_way_trees() {
    let mut failed = Vec::new();
    let mut completed = [0_usize; SHAPES.len()];
    for (shape, &(size, left, right)) in SHAPES.iter().enumerate() {
        for seed in 0..64_u64 {
            let mut random = Random(seed);
            let pool = Pool::default();
            let mut base = Model::new();
            generated_tree(&mut base, &mut random, size);
            let mut ours = base.fork(10_000, 2_000_000);
            generated_change(&mut ours, &mut random, left);
            let mut theirs = base.fork(20_000, 3_000_000);
            generated_change(&mut theirs, &mut random, right);
            let [b, o, t] = roots(&pool, &base, &ours, &theirs);
            for (mirror, roots) in [("", [b, o, t]), (" mirrored", [b, t, o])] {
                let name = format!("generated {shape}/{seed}{mirror}");
                match compare(&name, &pool, roots, RulesFrom::Ours) {
                    Ok(Some(Side::Theirs)) => completed[shape] += 1,
                    Ok(_) => {}
                    Err(failure) => {
                        eprintln!("{failure}");
                        failed.push(name);
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{failed:?}: {DIFFERS} or failed");
    // Cases a walk of theirs completed, so the comparison tested it, of 128
    // per shape: the others reran as walks of ours.
    eprintln!("walks of theirs completed, per shape: {completed:?}");
    assert!(completed.iter().all(|&count| count > 0), "{completed:?}");
}

/// Files of the count test's base, in ten folders.
const BASE_FILES: usize = 1_000;

/// The count test's three roots: a base of [`BASE_FILES`] files; the larger
/// side adds `added` files in folders of 100, the smaller edits one file
/// and adds one. `larger` names the larger side.
fn one_sided(pool: &Pool, added: usize, larger: Side) -> [FilesystemRootId; 3] {
    let mut base = Model::new();
    for folder in 0..BASE_FILES / 100 {
        base.mkdir(&format!("/d{folder}"));
        for file in 0..100 {
            base.write(&format!("/d{folder}/f{file}"), "base\n");
        }
    }
    let mut big = base.fork(100_000_000, 2_000_000);
    for folder in 0..added / 100 {
        big.mkdir(&format!("/new{folder}"));
        for file in 0..100 {
            big.write(&format!("/new{folder}/f{file}"), "new\n");
        }
    }
    let mut small = base.fork(200_000_000, 3_000_000);
    small
        .write("/d3/f7", "edited\n")
        .write("/d5/added", "added\n");
    match larger {
        Side::Ours => roots(pool, &base, &big, &small),
        Side::Theirs => roots(pool, &base, &small, &big),
    }
}

/// What one merge cost: serials decided, record jobs and records written
/// (the merge's, then the time phase's), rows compared and pages read.
fn costs(walked: &Walked) -> [u64; 7] {
    let outcome = &walked.outcome;
    [
        outcome.decided as u64,
        walked.records.jobs,
        walked.records.written,
        walked.time_records.jobs,
        walked.time_records.written,
        outcome.work.rows_compared,
        outcome.work.pages_read,
    ]
}

/// Piece 1's count test: a merge that walks the smaller side decides,
/// records and compares the same whether the larger side added 2k files or
/// 40k (20 times as many, past the resident threshold), on either side. The
/// probe that chooses reads branch pages of both tables, a few more for the
/// larger table. The time phase compares ours with the result, so it grows
/// with theirs' additions (piece 2); it is printed, not pinned.
#[test]
fn walking_the_smaller_side_is_flat_in_the_larger() {
    for larger in [Side::Theirs, Side::Ours] {
        let mut seen = Vec::new();
        for added in [2_000, 40_000] {
            let pool = Pool::default();
            let roots = one_sided(&pool, added, larger);
            let walked = merge(&pool, roots, WalkSide::Smaller, RulesFrom::Ours).expect("merge");
            let smaller = match larger {
                Side::Ours => Side::Theirs,
                Side::Theirs => Side::Ours,
            };
            assert_eq!(walked.outcome.walked, smaller, "{larger:?} larger, {added}");
            eprintln!(
                "{larger:?} larger by {added}: [decided, jobs, written, time jobs, time written, \
                 rows, pages] smaller {:?}",
                costs(&walked)
            );
            if added == 2_000 {
                let today = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
                eprintln!("walking ours {:?}", costs(&today));
                assert_eq!(logical(&pool, &walked), logical(&pool, &today));
            }
            seen.push(costs(&walked));
        }
        let (small, large) = (seen[0], seen[1]);
        assert_eq!(
            small[..3],
            large[..3],
            "{larger:?} larger: decided and records"
        );
        assert_eq!(small[5], large[5], "{larger:?} larger: rows compared");
        assert!(
            large[6] <= small[6] + 8,
            "{larger:?} larger: pages read {} then {}",
            small[6],
            large[6]
        );
    }
}

/// Recorded bindings of saved trees, as a Store's catalog holds them.
struct Hints(BTreeMap<u64, BTreeSet<(u64, String)>>);

impl Hints {
    fn of(models: &[&Model]) -> Self {
        let mut bindings: BTreeMap<u64, BTreeSet<(u64, String)>> = BTreeMap::new();
        for model in models {
            for (parent, names) in &model.dirs {
                for (name, child) in names {
                    bindings
                        .entry(*child)
                        .or_default()
                        .insert((*parent, name.clone()));
                }
            }
        }
        Self(bindings)
    }
}

impl BindingHints for Hints {
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>> {
        Ok(self
            .0
            .get(&child)
            .into_iter()
            .flatten()
            .map(|(parent, name)| (*parent, PathName::new(name).expect("name")))
            .collect())
    }
}

/// The publication lane's merge: bounded, walking theirs, records in memory.
fn lane(
    pool: &Pool,
    roots: [FilesystemRootId; 3],
    hints: &Hints,
    walk: WalkSide,
) -> ContentResult<MergeOutcome> {
    lane_with(pool, roots, hints, walk, None)
}

/// [`lane`] with the rules an earlier merge loaded.
fn lane_with(
    pool: &Pool,
    [base, ours, theirs]: [FilesystemRootId; 3],
    hints: &Hints,
    walk: WalkSide,
    reuse_rules: Option<&LoadedRules>,
) -> ContentResult<MergeOutcome> {
    let capacities = POLICY.capacities();
    let mut next = 1_000_000_u64;
    let mut fresh = || -> ContentResult<u64> {
        next += 1;
        Ok(next - 1)
    };
    let input = MergeInput {
        base,
        ours,
        theirs,
        labels: ["ours", "theirs"],
        rules_from: RulesFrom::Theirs,
        reuse_rules,
        policy: POLICY,
        capacities: &capacities,
        hints: Some(hints),
        decide_from: walk,
        bound: Some(1024),
    };
    let mut sink = pool.clone();
    Timing::disabled("lane", |timing| {
        merge_roots(pool, &mut sink, &input, &mut fresh, None, timing)
    })
    .0
}

/// The lane names its decisions on theirs, the side it walks, as before
/// piece 1. Its ours is a Workspace's tree, whose names the recorded
/// bindings (of saved Commits) do not hold: named there, a renamed folder's
/// files would be looked for across the whole Workspace tree, once per
/// decided serial, while the lane is held. Here the Workspace renamed `/a`
/// and a landing Commit edited a file inside it.
#[test]
fn the_lane_names_on_the_side_it_walks() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    let mut ours = base.fork(10_000, 2_000_000);
    ours.mv("/a", "/lib")
        .write("/lib/f.txt", "1\n2\nours\n4\n5\n");
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs.write("/a/f.txt", "1\n2\ntheirs\n4\n5\n");
    let roots = roots(&pool, &base, &ours, &theirs);
    let hints = Hints::of(&[&base, &theirs]);
    let outcome = lane(&pool, roots, &hints, WalkSide::Theirs).expect("lane merge");
    assert_eq!(outcome.walked, Side::Theirs);
    let paths: Vec<&str> = outcome.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["/a/f.txt"], "the lane reports at theirs' path");
    assert!(
        outcome.hinted,
        "recorded bindings named every path: {:?}",
        outcome.naming
    );
}

/// A file below thousands of folders is named: from recorded bindings up to
/// their bound of 4,096 names, past it by the breadth-first walk a merge then
/// takes. A call per folder had no stack for either (#1691).
#[test]
fn a_file_below_thousands_of_folders_is_named() {
    let pool = Pool::default();
    let mut model = Model::new();
    let mut folder = String::new();
    for depth in 1..=4_096 {
        folder.push_str("/d");
        model.mkdir(&folder);
        if depth >= 4_095 {
            model.write(&format!("{folder}/f"), "f\n");
        }
    }
    let (past, within) = (format!("{folder}/f"), format!("{}/f", &folder[2..]));
    let read = TreeTable::open(&pool, tree(&pool, &model, None)).expect("tree");
    let hints = Hints::of(&[&model]);
    for (path, hinted) in [(within, true), (past, false)] {
        let serial = model.get(&path);
        let wanted = BTreeSet::from([serial]);
        let named = name_from_hints(&pool, &hints, &read, &wanted, &mut NamingWork::default());
        let walked = locate(&pool, &read, &wanted, usize::MAX).expect("walk");
        assert!(walked == BTreeMap::from([(serial, path)]), "walked");
        assert!(
            named.expect("hints") == hinted.then_some(walked),
            "{hinted}"
        );
    }
}

/// A file whose content only one side changed is decided without its path,
/// though the other side gave it a new time or mode (#1409): a path costs a
/// Store read of the recorded names, and the times that merges write make
/// such files common. One whose content both changed is still named.
#[test]
fn a_file_only_one_side_edited_is_not_named() {
    let pool = Pool::default();
    let mut base = Model::new();
    base.mkdir("/d");
    for file in 0..10 {
        base.write(&format!("/d/f{file}"), "1\n2\n3\n");
    }
    base.symlink("/d/link", "base");
    let mut ours = base.fork(10_000, 2_000_000);
    let mut theirs = base.fork(20_000, 3_000_000);
    for file in 0..4 {
        ours.write(&format!("/d/f{file}"), "1\n2\nours\n");
        theirs.touch(&format!("/d/f{file}"));
    }
    for file in 4..8 {
        ours.touch(&format!("/d/f{file}"));
        theirs.write(&format!("/d/f{file}"), "theirs\n2\n3\n");
    }
    ours.retarget("/d/link", "ours").touch("/d/link");
    theirs.touch("/d/link");
    ours.touch("/d/f8").chmod("/d/f8", 0o600);
    theirs.touch("/d/f8");
    let merge = |base: &Model, ours: &Model, theirs: &Model| {
        let roots = roots(&pool, base, ours, theirs);
        let outcome = lane(&pool, roots, &Hints::of(&[base, theirs]), WalkSide::Theirs);
        (roots, outcome.expect("lane merge"))
    };
    let (roots, outcome) = merge(&base, &ours, &theirs);
    assert_eq!(outcome.naming.inodes, 0, "{:?}", outcome.naming);
    assert!(outcome.conflicts.is_empty(), "{:?}", outcome.conflicts);
    for file in 0..8 {
        let path = format!("/d/f{file}");
        let side = roots[if file < 4 { 1 } else { 2 }];
        assert_eq!(
            held(&pool, outcome.root, &path),
            held(&pool, side, &path),
            "{path} is as the side that edited it holds it"
        );
    }
    assert_eq!(
        held(&pool, outcome.root, "/d/link"),
        held(&pool, roots[1], "/d/link")
    );
    ours.write("/d/f9", "1\n2\nours\n");
    theirs.write("/d/f9", "theirs\n2\n3\n");
    let (_, outcome) = merge(&base, &ours, &theirs);
    assert_eq!(outcome.naming.inodes, 1, "{:?}", outcome.naming);
    let merged = held(&pool, outcome.root, "/d/f9");
    assert!(
        merged
            .as_deref()
            .is_some_and(|line| line.ends_with(" \"theirs\\n2\\nours\\n\"")),
        "{merged:?}"
    );

    // Another root with the base's bytes is a change of that side: it is
    // taken with its time, as when the other side did not change the file.
    let bytes = "same\n".repeat(POLICY.small_file_threshold_bytes() as usize / 4);
    let mut base = base.fork(5_000, 1_500_000);
    base.write("/d/same", &bytes);
    let mut ours = base.fork(10_000, 2_000_000);
    ours.touch("/d/same").node("/d/same").body = Body::Wider(bytes.into_bytes());
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs.touch("/d/same");
    let (sides, outcome) = merge(&base, &ours, &theirs);
    let content = |root| {
        let mut read = FilesystemRead::new(&pool, root).expect("reader");
        let inode = read.resolve_inode(base.get("/d/same")).expect("inode");
        inode.value.content_root
    };
    assert_ne!(content(sides[0]), content(sides[1]), "two stored forms");
    assert_eq!(outcome.naming.inodes, 0, "{:?}", outcome.naming);
    assert_eq!(content(outcome.root), content(sides[1]));
    assert_eq!(
        held(&pool, outcome.root, "/d/same"),
        held(&pool, sides[1], "/d/same")
    );
}

/// The lane walks theirs to the end, so it meets [`replaced`]'s case on
/// either side: a file one side edited and the other wrote again with the
/// base's bytes keeps the edit.
#[test]
fn the_lane_keeps_an_edit_the_other_side_wrote_again() {
    fn edit(m: &mut Model) {
        m.write("/top.txt", "t\nours\n2\n");
    }
    fn again(m: &mut Model) {
        m.rm("/top.txt").write("/top.txt", "t\n1\n2\n");
    }
    for (label, ours_change, theirs_change) in [
        ("", edit as Change, again as Change),
        (" mirrored", again, edit),
    ] {
        let pool = Pool::default();
        let mut base = Model::new();
        seed(&mut base);
        let mut ours = base.fork(10_000, 2_000_000);
        ours_change(&mut ours);
        let mut theirs = base.fork(20_000, 3_000_000);
        theirs_change(&mut theirs);
        let roots = roots(&pool, &base, &ours, &theirs);
        let hints = Hints::of(&[&base, &theirs]);
        let outcome = lane(&pool, roots, &hints, WalkSide::Theirs)
            .unwrap_or_else(|error| panic!("lane{label}: {error:?}"));
        assert_eq!(outcome.walked, Side::Theirs, "lane{label}");
        assert!(
            outcome.conflicts.is_empty(),
            "lane{label}: {:?}",
            outcome.conflicts
        );
        let line = held(&pool, outcome.root, "/top.txt");
        assert!(
            line.as_deref()
                .is_some_and(|line| line.starts_with("RegularFile ")
                    && line.ends_with(" \"t\\nours\\n2\\n\"")),
            "lane{label}: /top.txt holds {line:?}"
        );
    }
}

/// A bounded merge cannot choose its side: the probe is not bounded.
#[test]
fn a_bounded_merge_refuses_the_probe() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/b/y.txt", "ours\n");
    let mut theirs = base.fork(20_000, 3_000_000);
    theirs.write("/c/z.txt", "theirs\n");
    let roots = roots(&pool, &base, &ours, &theirs);
    let refused = lane(&pool, roots, &Hints::of(&[&base]), WalkSide::Smaller);
    assert!(
        matches!(refused, Err(ContentError::InvalidRecord(_))),
        "{refused:?}"
    );
}

/// A base of `files` files in folders of 100 (`/d0/f0` …), then
/// `/late.txt` at a serial above every serial either side adds.
fn late_base(files: usize) -> Model {
    let mut base = Model::new();
    for folder in 0..files / 100 {
        base.mkdir(&format!("/d{folder}"));
        for file in 0..100 {
            base.write(&format!("/d{folder}/f{file}"), "base\n");
        }
    }
    let mut base = base.fork(900_000_000, base.clock);
    base.write("/late.txt", "late\n");
    base
}

/// Adds `files` files in new folders of 100, `/<prefix>0/f0` ….
fn add_files(model: &mut Model, prefix: &str, files: usize) {
    for folder in 0..files / 100 {
        model.mkdir(&format!("/{prefix}{folder}"));
        for file in 0..100 {
            model.write(&format!("/{prefix}{folder}/f{file}"), "new\n");
        }
    }
}

/// Merge records a walk writes only once its state passes the resident
/// bound (8 MiB): under it, the walk writes none of the merge's own kinds.
const SPILLED: u64 = 1_000;

/// A walk of theirs past the merge's resident bound: theirs adds 40k files
/// and edits `/late.txt`, the last serial walked; ours adds one file. The
/// walk completes with its state in the records, as today's result. When
/// ours deleted `/late.txt` too, the walk of theirs stops only there, after
/// deciding all 40k, and the walk of ours gives today's result. (That
/// stopped pass holds its state in memory.)
#[test]
fn walks_of_theirs_past_the_resident_bound() {
    let pool = Pool::default();
    let base = late_base(1_000);
    let mut ours = base.fork(10_000_000, 2_000_000);
    ours.write("/o.txt", "o\n");
    let mut deleted = ours.clone();
    deleted.rm("/late.txt");
    let mut theirs = base.fork(100_000_000, 3_000_000);
    add_files(&mut theirs, "new", 40_000);
    theirs.write("/late.txt", "late theirs\n");
    let base_root = tree(&pool, &base, None);
    let side = |model: &Model| tree(&pool, model, Some((&base, base_root)));
    let theirs_root = side(&theirs);
    for (ours, rerun) in [(&ours, false), (&deleted, true)] {
        let roots = [base_root, side(ours), theirs_root];
        let today = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
        let walked = merge(&pool, roots, WalkSide::Theirs, RulesFrom::Ours).expect("merge");
        let [first, second] = walked.records.by_attempt();
        eprintln!("rerun {rerun}: merge records by attempt: {first}, {second}");
        if rerun {
            assert_eq!(walked.outcome.walked, Side::Ours);
        } else {
            assert_eq!(walked.outcome.walked, Side::Theirs);
            assert!(first > SPILLED && second == 0, "{first}, {second}");
        }
        assert_eq!(
            logical(&pool, &today),
            logical(&pool, &walked),
            "rerun {rerun}"
        );
    }
}

/// A walk of theirs stops at the first case it leaves to a walk of ours:
/// here the third serial, before 2k additions it would otherwise decide.
#[test]
fn a_rerun_stops_at_its_first_trigger() {
    let pool = Pool::default();
    let base = late_base(1_000);
    let mut ours = base.fork(10_000_000, 2_000_000);
    ours.rm("/d0/f0");
    let mut theirs = base.fork(100_000_000, 3_000_000);
    theirs.write("/d0/f0", "theirs\n");
    add_files(&mut theirs, "new", 2_000);
    let roots = roots(&pool, &base, &ours, &theirs);
    let today = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
    let rerun = merge(&pool, roots, WalkSide::Theirs, RulesFrom::Ours).expect("merge");
    assert_eq!(rerun.outcome.walked, Side::Ours);
    eprintln!(
        "decided: walking ours {}, rerun {}",
        today.outcome.decided, rerun.outcome.decided
    );
    // At most one window of theirs' changes before the walk of ours.
    assert!(
        rerun.outcome.decided <= today.outcome.decided + 256,
        "decided {} then {}",
        today.outcome.decided,
        rerun.outcome.decided
    );
    assert_eq!(logical(&pool, &today), logical(&pool, &rerun));
}

/// A merge whose smaller side is theirs and meets a trigger costs at most
/// a walk of each side: ours adds 2k files and deletes `/d3/f7`, theirs edits
/// it and adds one file.
#[test]
fn a_rerun_costs_at_most_both_walks() {
    let pool = Pool::default();
    let base = late_base(1_000);
    let mut ours = base.fork(100_000_000, 2_000_000);
    add_files(&mut ours, "new", 2_000);
    let plain = ours.clone();
    ours.rm("/d3/f7");
    let mut theirs = base.fork(200_000_000, 3_000_000);
    theirs
        .write("/d3/f7", "theirs\n")
        .write("/d5/added", "added\n");
    let rerun_roots = roots(&pool, &base, &ours, &theirs);
    let plain_roots = roots(&pool, &base, &plain, &theirs);
    let chosen = merge(&pool, rerun_roots, WalkSide::Smaller, RulesFrom::Ours).expect("merge");
    let ours_walk = merge(&pool, rerun_roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
    let theirs_walk = merge(&pool, plain_roots, WalkSide::Theirs, RulesFrom::Ours).expect("merge");
    // The probe picked theirs, whose walk stopped and counts: a walk of
    // ours chosen directly would decide what the walk of ours does.
    assert_eq!(chosen.outcome.walked, Side::Ours);
    assert!(
        chosen.outcome.decided > ours_walk.outcome.decided,
        "walked theirs first"
    );
    assert_eq!(theirs_walk.outcome.walked, Side::Theirs);
    let (both, ours_cost, theirs_cost) = (costs(&chosen), costs(&ours_walk), costs(&theirs_walk));
    eprintln!(
        "[decided, jobs, written] rerun {:?}, walking ours {:?}, walking theirs {:?}",
        &both[..3],
        &ours_cost[..3],
        &theirs_cost[..3]
    );
    for at in 0..3 {
        assert!(
            both[at] <= ours_cost[at] + theirs_cost[at],
            "{both:?} against {ours_cost:?} and {theirs_cost:?}"
        );
    }
    assert_eq!(logical(&pool, &chosen), logical(&pool, &ours_walk));
}

/// A lane merge with nothing of ours to merge takes theirs as it is. The
/// caller then stamps with the rules it holds from the merge before (#1409),
/// so a rule file that changed in between is loaded here too.
#[test]
fn a_lane_that_takes_theirs_whole_checks_the_rules_it_is_given() {
    let pool = Pool::default();
    let mut base = Model::new();
    seed(&mut base);
    let mut ours = base.fork(10_000, 2_000_000);
    ours.write("/a/f.txt", "1\n2\nours\n4\n5\n");
    let mut head = base.fork(20_000, 3_000_000);
    head.write("/new.txt", "head\n");
    let [base_root, ours_root, head_root] = roots(&pool, &base, &ours, &head);
    let hints = Hints::of(&[&base, &head]);
    let first = lane(
        &pool,
        [base_root, ours_root, head_root],
        &hints,
        WalkSide::Theirs,
    );
    let held = first.expect("first merge").rules.expect("rules loaded");
    let mut unrelated = head.fork(30_000, 4_000_000);
    unrelated.write("/later.txt", "later\n");
    let mut ruled = head.fork(40_000, 5_000_000);
    ruled.write("/.lww", "*.o\n").write("/later.o", "later\n");
    for (next, reloads) in [(&unrelated, false), (&ruled, true)] {
        let next = tree(&pool, next, Some((&head, head_root)));
        let taken = lane_with(
            &pool,
            [head_root, head_root, next],
            &hints,
            WalkSide::Theirs,
            Some(&held),
        )
        .expect("theirs taken");
        assert_eq!(taken.root, next);
        let loaded = taken.rules.map(|rules| rules.rules().is_empty());
        assert_eq!(loaded, reloads.then_some(false));
    }
}
