//! Shared content-built full-root fixture; test memory is external to product.
#![allow(dead_code)]
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed,
    tree::attribute::{
        build_attribute_tree, emit_value, AttributeEntry, AttributeKey, PortableMetadata,
    },
    DirectoryUpdate, FilesystemInput, FilesystemObjects, FilesystemResources, FilesystemRootId,
    InodeScope, InodeUpdate, PathName, SymlinkTarget,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    construct_bytes, AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult,
    FinalizedConsumer, FinalizedObject, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone, Default)]
pub struct Store {
    pub objects: Arc<Mutex<BTreeMap<ObjectId, Vec<u8>>>>,
    pub demand: Arc<AtomicU64>,
    pub lengths: Arc<Mutex<BTreeMap<ObjectId, u64>>>,
    /// Canonical bytes served upstream, to tell metadata demand from payload.
    pub served: Arc<AtomicU64>,
    /// Object batch demands: one per `read_canonical_batch` call, whatever
    /// the number of objects it names. A window's SQL batches, not its rows.
    pub batches: Arc<AtomicU64>,
    /// Length demands that asked for several ids in one call.
    pub length_batches: Arc<AtomicU64>,
    /// Length demands that asked for one id at a time.
    pub length_demands: Arc<AtomicU64>,
}
impl AuthenticatedObjects for Store {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demand.fetch_add(ids.len() as u64, Ordering::Relaxed);
        self.batches.fetch_add(1, Ordering::Relaxed);
        let objects = self.objects.lock().unwrap();
        ids.iter()
            .map(|id| {
                let value = objects
                    .get(id)
                    .cloned()
                    .ok_or(ContentError::MissingObject)?;
                self.served.fetch_add(value.len() as u64, Ordering::Relaxed);
                Ok(value)
            })
            .collect()
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.demand.fetch_add(ids.len() as u64, Ordering::Relaxed);
        self.batches.fetch_add(1, Ordering::Relaxed);
        let objects = self.objects.lock().unwrap();
        Ok(ids
            .iter()
            .map(|id| {
                let value = objects
                    .get(id)
                    .cloned()
                    .ok_or(ContentError::MissingObject)?;
                self.served.fetch_add(value.len() as u64, Ordering::Relaxed);
                Ok(value)
            })
            .collect())
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
}
impl layerfs_vfs::FileLengths for Store {
    fn sibling_lengths(
        &self,
        ids: &[ObjectId],
        requested: ObjectId,
    ) -> layerfs_vfs::WorkspaceResult<Vec<Option<u64>>> {
        self.length_batches.fetch_add(1, Ordering::Relaxed);
        let lengths = self.lengths.lock().unwrap();
        ids.iter()
            .map(|id| {
                let length = lengths.get(id).copied();
                if *id == requested && length.is_none() {
                    return Err(ContentError::MissingObject.into());
                }
                Ok(length)
            })
            .collect()
    }
    fn file_length(&self, id: ObjectId) -> layerfs_vfs::WorkspaceResult<u64> {
        self.length_demands.fetch_add(1, Ordering::Relaxed);
        self.lengths
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .ok_or(ContentError::MissingObject.into())
    }
    fn file_lengths(&self, ids: &[ObjectId]) -> layerfs_vfs::WorkspaceResult<Vec<u64>> {
        self.length_batches.fetch_add(1, Ordering::Relaxed);
        let lengths = self.lengths.lock().unwrap();
        ids.iter()
            .map(|id| {
                lengths
                    .get(id)
                    .copied()
                    .ok_or(ContentError::MissingObject.into())
            })
            .collect()
    }
}
impl FinalizedConsumer for Store {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.objects
            .lock()
            .unwrap()
            .insert(object.id(), object.canonical().to_vec());
        Ok(())
    }
}
pub fn name(s: &str) -> PathName {
    PathName::new(s).unwrap()
}
pub fn metadata(store: &Store, kind: InodeKind) -> ObjectId {
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(store, &mut sink);
    let portable = PortableMetadata {
        mode: match kind {
            InodeKind::Directory => 0o1777,
            InodeKind::Symlink => 0o777,
            _ => 0o644,
        },
        mtime_seconds: i64::MAX,
        mtime_nanoseconds: 999_999_999,
    };
    let mode = emit_value(&mut objects, &portable.mode_bytes(kind).unwrap()).unwrap();
    let time = emit_value(&mut objects, &portable.mtime_bytes().unwrap()).unwrap();
    build_attribute_tree(
        &mut objects,
        [
            Ok(AttributeEntry {
                key: AttributeKey::new("portable".into(), b"mode".to_vec()).unwrap(),
                value_root: mode,
            }),
            Ok(AttributeEntry {
                key: AttributeKey::new("portable".into(), b"mtime".to_vec()).unwrap(),
                value_root: time,
            }),
        ]
        .into_iter(),
    )
    .unwrap()
    .0
}
pub fn file(store: &Store, bytes: &[u8]) -> ObjectId {
    let mut sink = store.clone();
    let policy = ConstructionPolicy::frozen_default();
    let root = Timing::disabled("file", |scope| {
        construct_bytes(
            policy,
            &policy.capacities(),
            bytes,
            &mut sink,
            scope.child("construct"),
        )
    })
    .0
    .unwrap()
    .root;
    store
        .lengths
        .lock()
        .unwrap()
        .insert(root, bytes.len() as u64);
    root
}
pub struct Fixture {
    pub store: Store,
    pub root: FilesystemRootId,
    pub scope: InodeScope,
    pub bytes: Vec<u8>,
}
pub fn fixture() -> Fixture {
    fixture_with(
        (0..400_000)
            .map(|i| ((i * 17 + i / 128) % 251) as u8)
            .collect(),
    )
}
/// The same tree with `bytes` as the content of the large file, serial 8.
pub fn fixture_with(bytes: Vec<u8>) -> Fixture {
    fixture_built(bytes, file)
}
/// The same tree with serial 8's content root built from `bytes` by `large`.
pub fn fixture_built(bytes: Vec<u8>, large: impl FnOnce(&Store, &[u8]) -> ObjectId) -> Fixture {
    let store = Store::default();
    let scope = scope_for_seed([11; 32]);
    let small = file(&store, b"original\0\xff");
    let large = large(&store, &bytes);
    let symlink = SymlinkTarget::new(b"../.git/index".to_vec())
        .unwrap()
        .finalize()
        .unwrap();
    let target = symlink.id();
    store.clone().accept(symlink).unwrap();
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let link_meta = metadata(&store, InodeKind::Symlink);
    let inodes: Vec<_> = (1..=8)
        .map(|serial| {
            let (kind, content_root, metadata_root) = match serial {
                2 => (InodeKind::RegularFile, small, file_meta),
                3 => (InodeKind::Symlink, target, link_meta),
                8 => (InodeKind::RegularFile, large, file_meta),
                _ => (
                    InodeKind::Directory,
                    ObjectId::for_bytes(b"new-directory"),
                    dir_meta,
                ),
            };
            InodeUpdate {
                serial,
                value: InodeValue {
                    kind,
                    content_root,
                    metadata_root: layerfs_content::object::inode_leaf::InodeMetadata::Root(
                        metadata_root,
                    ),
                    namespace_ref_count: 0,
                },
            }
        })
        .collect();
    let directories = vec![
        DirectoryUpdate {
            parent: 1,
            changes: vec![
                (name(".git"), Some(4)),
                (name("alias"), Some(2)),
                (name("cache"), Some(6)),
                (name("file"), Some(2)),
                (name("node_modules"), Some(5)),
                (name("output"), Some(7)),
                (name("symlink"), Some(3)),
            ],
        },
        DirectoryUpdate {
            parent: 4,
            changes: vec![(name("index"), Some(8))],
        },
        DirectoryUpdate {
            parent: 5,
            changes: vec![(name("pkg"), Some(8))],
        },
        DirectoryUpdate {
            parent: 6,
            changes: vec![(name("state"), Some(8))],
        },
        DirectoryUpdate {
            parent: 7,
            changes: vec![(name("result"), Some(8))],
        },
    ];
    let new: Vec<_> = (1..=8).collect();
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let input = FilesystemInput {
        base: None,
        scope,
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new,
        resources: FilesystemResources::default(),
    };
    let root = build_filesystem(&mut objects, &input, None).unwrap().root;
    Fixture {
        store,
        root,
        scope,
        bytes,
    }
}
