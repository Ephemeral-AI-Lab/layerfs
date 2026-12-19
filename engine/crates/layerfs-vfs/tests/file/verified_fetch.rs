//! A fetched object is authenticated once, where its bytes were read, and
//! the client only compares it with the identity demanded for it
//! (layerfs-project#392). A provider of bytes has every answer verified by
//! the trait's default. A provider that hands on verified objects, as the
//! Store ports do, is trusted for the hash and nothing else: an object under
//! another identity, or one past the object ceiling, is refused on each path
//! that fetches (a demand, a budgeted demand, a read-ahead and a sibling
//! prefetch), and nothing of a refused answer reaches the cache. Each
//! provider is wired with and without a sibling port.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemRootId, InodeScope, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, VerifiedObject,
};
use layerfs_vfs::{
    BaseView, CanonicalCache, CanonicalClient, FileLengths, Need, SiblingReads, VisitFacts,
};
use std::collections::BTreeSet;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{Arc, Mutex};

const MIB: usize = 1024 * 1024;
/// One kernel read request.
const READ: usize = 128 * 1024;
/// The client's per-object ceiling, `CANONICAL_BYTES` in `base/fetch.rs`.
const OBJECT_CEILING: usize = 16 * MIB;
/// Small files of one directory, read one after another.
const FILES: u64 = 24;
/// Serials: the root, its one directory, the small files, then a large one.
const DIR: u64 = 2;
const FIRST: u64 = 3;
const LARGE: u64 = FIRST + FILES;
/// Small files a sequential read of the second one prefetches behind it.
const SIBLINGS: u64 = 8;

struct Built {
    store: Store,
    root: FilesystemRootId,
    scope: InodeScope,
    small: Vec<Vec<u8>>,
    large: Vec<u8>,
}

fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// A directory of distinct small whole files and one chunked file of 4 MiB.
fn build() -> Built {
    let store = Store::default();
    let scope = scope_for_seed([12; 32]);
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let directory = |serial| InodeUpdate {
        serial,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"new-directory"),
            metadata_root: InodeMetadata::Root(dir_meta),
            namespace_ref_count: 0,
        },
    };
    let small: Vec<Vec<u8>> = (0..FILES)
        .map(|n| {
            format!("file {n} of the sibling window\n")
                .repeat(3)
                .into_bytes()
        })
        .collect();
    let large = noise(4 * MIB);
    let mut inodes = vec![directory(1), directory(DIR)];
    let mut changes = Vec::new();
    for (n, bytes) in small.iter().enumerate() {
        let root = file(&store, bytes);
        inodes.push(InodeUpdate {
            serial: FIRST + n as u64,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: root,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        });
        changes.push((name(&format!("f{n:03}")), Some(FIRST + n as u64)));
    }
    inodes.push(InodeUpdate {
        serial: LARGE,
        value: InodeValue {
            kind: InodeKind::RegularFile,
            content_root: file(&store, &large),
            metadata_root: InodeMetadata::Root(file_meta),
            namespace_ref_count: 0,
        },
    });
    changes.push((name("large"), Some(LARGE)));
    let directories = vec![
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name("d"), Some(DIR))],
        },
        DirectoryUpdate {
            parent: DIR,
            changes,
        },
    ];
    let new: Vec<_> = (1..=LARGE).collect();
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
    Built {
        store,
        root,
        scope,
        small,
        large,
    }
}

/// What an answer carries instead of the object demanded.
#[derive(Clone, Copy)]
struct Fault {
    /// The object answered wrongly: by its id or, with `None`, the first of
    /// the next batch naming more than 32 ids, which is a read-ahead.
    id: Option<ObjectId>,
    /// A verified object past the object ceiling, not another object.
    oversized: bool,
}

#[derive(Default)]
struct Served {
    fault: Mutex<Option<Fault>>,
    /// The ids of each demand, in order.
    demands: Mutex<Vec<Vec<ObjectId>>>,
}
impl Served {
    fn arm(&self, fault: Fault) {
        *self.fault.lock().unwrap() = Some(fault);
    }
    /// The armed fault, when this batch is the one it waits for; it fires once.
    fn take(&self, ids: &[ObjectId]) -> Option<Fault> {
        let mut fault = self.fault.lock().unwrap();
        let waits = match fault.map(|wanted| wanted.id) {
            Some(None) => ids.len() > 32,
            Some(Some(id)) => ids.contains(&id),
            None => false,
        };
        waits.then(|| fault.take()).flatten()
    }
    fn note(&self, ids: &[ObjectId]) {
        self.demands.lock().unwrap().push(ids.to_vec());
    }
    fn forget_demands(&self) {
        self.demands.lock().unwrap().clear();
    }
    fn demanded(&self) -> Vec<Vec<ObjectId>> {
        self.demands.lock().unwrap().clone()
    }
    /// Where the fault lands in `ids`.
    fn at(&self, fault: Fault, ids: &[ObjectId]) -> usize {
        fault
            .id
            .and_then(|id| ids.iter().position(|held| *held == id))
            .unwrap_or(0)
    }
}

/// The fixture's objects behind the client, as one kind of provider.
trait Provider: AuthenticatedObjects + Send + Sync + SiblingReads + 'static {
    fn new(store: Store, served: Arc<Served>) -> Self;
}

/// Answers bytes: the trait's verified reads are their defaults, and the
/// armed fault damages one byte of the object it names.
#[derive(Clone)]
struct Bytes {
    store: Store,
    served: Arc<Served>,
}
impl Provider for Bytes {
    fn new(store: Store, served: Arc<Served>) -> Self {
        Self { store, served }
    }
}
impl Bytes {
    fn damage(&self, fault: Fault, ids: &[ObjectId], values: &mut [Vec<u8>]) {
        let first = self.served.at(fault, ids);
        values[first][0] ^= 1;
    }
}
impl AuthenticatedObjects for Bytes {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.served.note(ids);
        let mut values = self.store.read_canonical_batch(ids)?;
        if let Some(fault) = self.served.take(ids) {
            self.damage(fault, ids, &mut values);
        }
        Ok(values)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        _bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read_canonical_batch(ids)
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.served.note(ids);
        let mut values = self.store.read_canonical_each(ids)?;
        if let Some(fault) = self.served.take(ids) {
            let first = self.served.at(fault, ids);
            if let Ok(value) = &mut values[first] {
                value[0] ^= 1;
            }
        }
        Ok(values)
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
}
impl SiblingReads for Bytes {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.read_canonical_each(ids)
    }
}

/// Hashes what it returns and overrides the verified reads, as the Store
/// ports do. The armed fault answers the object it names with another
/// object the Store holds (the one demanded next to it, when there is one)
/// or with one past the object ceiling.
#[derive(Clone)]
struct Hashing {
    store: Store,
    served: Arc<Served>,
}
impl Provider for Hashing {
    fn new(store: Store, served: Arc<Served>) -> Self {
        Self { store, served }
    }
}
impl Hashing {
    fn objects(&self, ids: &[ObjectId]) -> Vec<VerifiedObject> {
        let mut objects: Vec<VerifiedObject> = ids
            .iter()
            .map(|id| VerifiedObject::hash(bytes(&self.store, *id)))
            .collect();
        if let Some(fault) = self.served.take(ids) {
            let at = self.served.at(fault, ids);
            objects[at] = if fault.oversized {
                VerifiedObject::hash(vec![0_u8; OBJECT_CEILING + 1])
            } else if ids.len() > 1 {
                objects[(at + 1) % ids.len()].clone()
            } else {
                let held = self.store.objects.lock().unwrap();
                let next = held.range((Excluded(ids[at]), Unbounded)).next();
                let (_, value) = next.or_else(|| held.range(..ids[at]).next_back()).unwrap();
                VerifiedObject::hash(value.clone())
            };
        }
        objects
    }
}
impl AuthenticatedObjects for Hashing {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.store.read_canonical_batch(ids)
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
    fn read_verified_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedObject>> {
        self.served.note(ids);
        Ok(self.objects(ids))
    }
    fn read_verified_batch_within(
        &self,
        ids: &[ObjectId],
        _bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<VerifiedObject>> {
        self.read_verified_batch(ids)
    }
    fn read_verified_each(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        self.served.note(ids);
        Ok(self.objects(ids).into_iter().map(Ok).collect())
    }
}
impl SiblingReads for Hashing {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.store.read_canonical_each(ids)
    }
    fn read_siblings_verified(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        self.read_verified_each(ids)
    }
}

fn bytes(store: &Store, id: ObjectId) -> Vec<u8> {
    store.objects.lock().unwrap()[&id].clone()
}

fn open<P: Provider>(
    source: Arc<P>,
    siblings: bool,
    f: &Built,
) -> (BaseView, Arc<CanonicalClient>) {
    let lengths: Arc<dyn FileLengths + Send + Sync> = Arc::new(f.store.clone());
    let client = CanonicalClient::with_cache(
        source.clone(),
        Some(lengths),
        Arc::new(CanonicalCache::new(64 * MIB)),
    );
    let client = Arc::new(match siblings {
        true => client.with_sibling_reads(source as Arc<dyn SiblingReads>),
        false => client,
    });
    let base = BaseView::open(client.clone(), f.root, f.scope).unwrap();
    (base, client)
}

fn read(base: &BaseView, serial: u64, offset: usize, length: u32) -> Vec<u8> {
    let mut out = Vec::new();
    base.plan_read(serial, offset as u64, length)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    out
}

fn within(client: &CanonicalClient, ids: &[ObjectId], budget: usize) -> ContentResult<()> {
    layerfs_telemetry::timer::Timing::disabled("within", |scope| {
        client
            .read_canonical_batch_within(ids, budget, scope.child("read"))
            .map(drop)
    })
    .0
}

/// What the cache holds, and the bytes it authenticated to hold them.
fn held(client: &CanonicalClient) -> (usize, usize, u64) {
    let work = client.diagnostics().unwrap();
    (
        work.cached_objects,
        work.charged_cache_bytes,
        work.authenticated_bytes,
    )
}

fn root(base: &BaseView, serial: u64) -> ObjectId {
    base.inode(serial).unwrap().value.content_root
}

/// A fresh client over `P`, with a sibling port when `siblings`, and the
/// small files' directory registered for its prefetch.
fn opened<P: Provider>(f: &Built, siblings: bool) -> (Arc<Served>, BaseView, Arc<CanonicalClient>) {
    let served = Arc::new(Served::default());
    let (base, client) = open(
        Arc::new(P::new(f.store.clone(), served.clone())),
        siblings,
        f,
    );
    VisitFacts::default()
        .supply(&base, &[Need::Name(DIR, name("f000"))], None)
        .unwrap();
    (served, base, client)
}

/// Every fetching path over one provider, with and without a sibling port:
/// a wrong answer is `refused`, and nothing of it reaches the cache.
fn refused_on_every_path<P: Provider>(refused: ContentError, oversized: bool) {
    for siblings in [false, true] {
        let f = build();

        // A demand, and a budgeted demand.
        let (served, base, client) = opened::<P>(&f, siblings);
        let (a, b) = (root(&base, FIRST + 20), root(&base, FIRST + 21));
        for budgeted in [false, true] {
            served.arm(Fault {
                id: Some(a),
                oversized,
            });
            let before = held(&client);
            let answer = match budgeted {
                true => within(&client, &[a, b], 64 * 1024),
                false => client.read_canonical(a).map(drop),
            };
            assert_eq!(answer.unwrap_err(), refused);
            assert_eq!(held(&client), before);
        }
        // Neither object was kept: both are fetched again, and then served.
        served.forget_demands();
        assert_eq!(
            client.read_canonical_batch(&[a, b]).unwrap(),
            [bytes(&f.store, a), bytes(&f.store, b)]
        );
        assert_eq!(served.demanded(), vec![vec![a, b]]);

        // A read-ahead: its chunk batch fails, so the read fails, and none
        // of that batch is kept: reading on fetches every chunk of it again.
        assert_eq!(read(&base, LARGE, 0, READ as u32), f.large[..READ]);
        served.forget_demands();
        served.arm(Fault {
            id: None,
            oversized,
        });
        let mut out = Vec::new();
        let plan = base.plan_read(LARGE, READ as u64, READ as u32).unwrap();
        assert_eq!(plan.emit(&mut out).unwrap_err(), refused);
        assert!(out.is_empty());
        let demands = served.demanded();
        let ahead = demands
            .iter()
            .filter(|ids| ids.len() > 32)
            .map(Vec::as_slice)
            .collect::<Vec<_>>();
        assert_eq!(ahead.len(), 1, "one chunk batch, not {demands:?}");
        served.forget_demands();
        for at in (READ..f.large.len()).step_by(READ) {
            let end = (at + READ).min(f.large.len());
            assert_eq!(read(&base, LARGE, at, READ as u32), f.large[at..end]);
        }
        let again: BTreeSet<ObjectId> = served.demanded().into_iter().flatten().collect();
        let kept = ahead[0].iter().filter(|id| !again.contains(id)).count();
        assert_eq!(kept, 0, "{} of {} chunks were kept", kept, ahead[0].len());

        // A sibling prefetch with a wrong sibling: the read goes through,
        // the other siblings are served from the cache, and the wrong one
        // is fetched again when it is read.
        let (served, base, _) = opened::<P>(&f, siblings);
        assert_eq!(read(&base, FIRST, 0, 4096), f.small[0]);
        let roots: Vec<ObjectId> = (0..=SIBLINGS).map(|n| root(&base, FIRST + n)).collect();
        served.forget_demands();
        served.arm(Fault {
            id: Some(roots[5]),
            oversized,
        });
        assert_eq!(read(&base, FIRST + 1, 0, 4096), f.small[1]);
        let demands = served.demanded();
        assert_eq!(demands.len(), 1, "{demands:?}");
        assert_eq!(demands[0], roots[1..], "one batch behind the demanded file");
        served.forget_demands();
        for n in 2..=SIBLINGS as usize {
            assert_eq!(read(&base, FIRST + n as u64, 0, 4096), f.small[n]);
        }
        let batch: BTreeSet<ObjectId> = roots[1..].iter().copied().collect();
        let fetched: BTreeSet<ObjectId> = served
            .demanded()
            .into_iter()
            .flatten()
            .filter(|id| batch.contains(id))
            .collect();
        assert_eq!(fetched, BTreeSet::from([roots[5]]));

        // A sibling prefetch whose demanded file is wrong: the read is
        // refused, and nothing of the batch is kept.
        let (served, base, client) = opened::<P>(&f, siblings);
        assert_eq!(read(&base, FIRST, 0, 4096), f.small[0]);
        let demanded = root(&base, FIRST + 1);
        served.forget_demands();
        served.arm(Fault {
            id: Some(demanded),
            oversized,
        });
        let before = held(&client);
        assert!(
            matches!(
                base.plan_read(FIRST + 1, 0, 4096),
                Err(error) if error == refused
            ),
            "the demanded file's wrong answer is refused"
        );
        let demands = served.demanded();
        assert_eq!(demands.len(), 1, "{demands:?}");
        assert_eq!(demands[0][0], demanded);
        assert_eq!(held(&client), before);
    }
}

#[test]
fn bytes_are_verified_on_every_fetching_path() {
    refused_on_every_path::<Bytes>(ContentError::IdentityMismatch, false);
}

#[test]
fn another_objects_identity_is_refused_on_every_fetching_path() {
    refused_on_every_path::<Hashing>(ContentError::IdentityMismatch, false);
}

#[test]
fn an_object_past_the_ceiling_is_refused_on_every_fetching_path() {
    refused_on_every_path::<Hashing>(
        ContentError::ObjectLimitExceeded {
            limit: OBJECT_CEILING,
            actual: OBJECT_CEILING + 1,
        },
        true,
    );
}
