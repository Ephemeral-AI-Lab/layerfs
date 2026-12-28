//! A real SQLite Store read cold through its ports and the shared cache
//! (layerfs-project#392). Storage authenticates each object once, where it
//! rebuilds it (a whole record, a delta, a pooled inode leaf or a program
//! page), the ports hand the verified object on, and the client compares it
//! with the identity demanded for it. Every object the head reaches reads
//! back to its own id; a sibling prefetch and a chunked read-ahead go
//! through; and a byte changed where the Store holds an object is refused by
//! Storage and never reaches the cache: by the pack's own digest, or, with
//! that digest agreeing, by the object's identity.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::installed;
use layerfs_content::file::cdc::MAXIMUM_CHUNK_BYTES;
use layerfs_content::filesystem::{InodeScope, PathName};
use layerfs_content::object::decode_references;
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, ObjectId, ObjectRole,
};
use layerfs_history::{BranchId, BranchSnapshot, HistoryName, LayerStackId};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::pack::layout::PackLane;
use layerfs_storage::port::ObjectKey;
use layerfs_storage::Storage;
use layerfs_store_service::store::{checked_base, StorePorts};
use layerfs_store_service::StoreService;
use layerfs_vfs::{BaseView, Need, SiblingReads, VisitFacts};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

const MIB: usize = 1024 * 1024;
/// Small files of one directory.
const SMALL: usize = 40;
/// Bytes one kernel read asks for.
const READ: u32 = 128 * 1024;
/// The line of `edited.txt` the second Commit replaces.
const TOKEN: &str = "the-one-line-to-edit";
const REPLACED: &str = "the-line-the-second-commit-wrote";
const EDITED: &str =
    "first line of the text file\nthe-one-line-to-edit\nlast line of the text file\n";
const ADDED: &[u8] = b"the file the second Commit added to the directory\n";
/// Where the second Commit rewrites the large file.
const REWRITE: std::ops::Range<usize> = MIB..MIB + 8 * 1024;
/// A byte of the large file the second Commit kept, far from its rewrite.
const CHANGED: usize = 4 * MIB + 100;
/// How a changed object's own read is refused: Storage found bytes that do
/// not hash to the identity demanded for them.
const INTEGRITY: ContentError = ContentError::ProviderFailure {
    what: "Store object demand: storage integrity",
};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn name(value: &str) -> PathName {
    PathName::new(value).unwrap()
}

/// `length` bytes that repeat in no other salt.
fn noise(length: usize, salt: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ (salt + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn small(n: usize) -> Vec<u8> {
    format!("small file {n:03} of the verified reads\n").into_bytes()
}

fn edited(replacement: &str) -> Vec<u8> {
    EDITED.replace(TOKEN, replacement).into_bytes()
}

/// `large.bin` as the second Commit leaves it: the Init bytes with a
/// window in their second MiB rewritten.
fn large() -> Vec<u8> {
    let mut bytes = noise(6 * MIB, 1);
    bytes[REWRITE].copy_from_slice(&noise(REWRITE.len(), 7));
    bytes
}

/// The source project: a directory of distinct small files, a chunked file
/// and a text file.
fn source(root: &Path) -> usize {
    std::fs::create_dir(root.join("small")).unwrap();
    for n in 0..SMALL {
        std::fs::write(root.join("small").join(format!("f{n:03}")), small(n)).unwrap();
    }
    std::fs::write(root.join("large.bin"), noise(6 * MIB, 1)).unwrap();
    std::fs::write(root.join("edited.txt"), edited(TOKEN)).unwrap();
    SMALL + 3
}

fn call(service: &StoreService, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    let fields = fields.into_iter().chain([("project", text("installed"))]);
    layerfs_store_service::families::call(
        service,
        &SdkCall {
            method: method.to_owned(),
            args: SdkValue::Map(fields.map(|(key, value)| (key.to_owned(), value)).collect()),
        },
    )
    .unwrap_or_else(|refusal| panic!("{method} refused: {refusal:?}"))
}

fn open(fixture: &installed::Fixture, template: &str) -> StoreService {
    StoreService::open_direct(
        &fixture.config.path,
        installed::BINDING,
        installed::CURSOR,
        &fixture.directory.join(template),
    )
    .unwrap()
}

fn work() -> BranchId {
    BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new("work").unwrap(),
    )
}

/// An installed Store whose Branch `work` holds a second Commit over the
/// Init: a text file edited, the large file rewritten in one window and a
/// file added to the directory, so it stores delta records and program
/// pages beside the Init's whole records. With `work`'s head.
fn committed(label: &str) -> (installed::Fixture, BranchSnapshot) {
    let fixture = installed::Fixture::built(label, source);
    let service = open(&fixture, "overlay-commits.sqlite");
    call(&service, "branch.fork", vec![("name", text("work"))]);
    for (path, bytes) in [
        ("/edited.txt", edited(REPLACED)),
        ("/large.bin", large()),
        ("/small/new", ADDED.to_vec()),
    ] {
        let answer = call(
            &service,
            "file.write",
            vec![
                ("branch", text("work")),
                ("path", text(path)),
                ("bytes", SdkValue::Bytes(bytes)),
            ],
        );
        assert_eq!(answer.get_text("kind"), Some("Committed"), "{path}");
    }
    let snapshot = service
        .store
        .published(|history| history.branch_snapshot_with_stack_name(work()))
        .unwrap()
        .unwrap()
        .0;
    service.close().unwrap();
    (fixture, snapshot)
}

/// A fresh operation over the installed Store: its ports and a base view.
fn view(service: &StoreService, snapshot: &BranchSnapshot) -> (BaseView, Arc<StorePorts>) {
    let ports = service.store.ports(snapshot.scope);
    let base = checked_base(ports.client(), snapshot).unwrap();
    (base, ports)
}

/// One kernel-sized read window, or its refusal.
fn window(base: &BaseView, serial: u64, offset: usize) -> Result<Vec<u8>, ContentError> {
    let mut out = Vec::new();
    base.plan_read(serial, offset as u64, READ)?
        .emit(&mut out)?;
    Ok(out)
}

fn read(base: &BaseView, serial: u64, offset: u64, length: u32) -> Vec<u8> {
    let mut out = Vec::new();
    base.plan_read(serial, offset, length)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    out
}

/// Reads all of `serial` in kernel-sized windows, as the kernel does.
fn sequential(base: &BaseView, serial: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let piece = read(base, serial, out.len() as u64, READ);
        let last = piece.len() < READ as usize;
        out.extend(piece);
        if last {
            return out;
        }
    }
}

/// The directory of small files, registered for its sibling prefetch the
/// way a lookup registers it, and each file's serial and content root.
fn small_files(base: &BaseView, root: u64) -> (u64, Vec<(u64, ObjectId)>) {
    let dir = base.child(root, &name("small")).unwrap().serial;
    VisitFacts::default()
        .supply(base, &[Need::Name(dir, name("f000"))], None)
        .unwrap();
    let files = (0..SMALL)
        .map(|n| {
            let found = base.child(dir, &name(&format!("f{n:03}"))).unwrap();
            (found.serial, found.value.content_root)
        })
        .collect();
    (dir, files)
}

/// What the shared cache holds, and the bytes it authenticated to hold them.
fn held(service: &StoreService) -> (usize, u64) {
    let work = service.store.cache_work().unwrap();
    (work.cached_objects, work.authenticated_bytes)
}

/// Whether the shared cache holds `id`, asked without a Store read.
fn cached(ports: &StorePorts, id: ObjectId) -> bool {
    ports
        .resident()
        .cached_canonical_batch(&[id], usize::MAX)
        .unwrap()[0]
        .is_some()
}

/// How many of `chunks` the shared cache holds, asked without a Store read.
fn held_chunks(ports: &StorePorts, chunks: &[ObjectId]) -> usize {
    ports
        .resident()
        .cached_canonical_batch(chunks, usize::MAX)
        .unwrap()
        .into_iter()
        .flatten()
        .count()
}

/// The Store's own record of each object's role.
fn roles(path: &Path) -> BTreeMap<ObjectId, ObjectRole> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = connection
        .prepare("SELECT object_id, role FROM object_location")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, u8>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (id, role) = row.unwrap();
            (
                ObjectId::from_bytes(&id).unwrap(),
                ObjectRole::from_code(role).unwrap(),
            )
        })
        .collect()
}

/// The objects `root` reaches: each is read whole through `read`, and cut
/// by the references its own bytes name.
fn closure(
    read: &mut dyn FnMut(&[ObjectId]) -> Vec<Vec<u8>>,
    root: ObjectId,
    roles: &BTreeMap<ObjectId, ObjectRole>,
    scope: InodeScope,
) -> Vec<ObjectId> {
    let policy = ConstructionPolicy::frozen_default();
    let mut seen = BTreeSet::new();
    let mut level = vec![root];
    while !level.is_empty() {
        let values = read(&level);
        let mut next = Vec::new();
        for (id, bytes) in level.iter().zip(values) {
            if !seen.insert(*id) {
                continue;
            }
            for child in decode_references(roles[id], &bytes, policy, scope).unwrap() {
                if !seen.contains(&child) {
                    next.push(child);
                }
            }
        }
        next.sort();
        next.dedup();
        level = next;
    }
    seen.into_iter().collect()
}

fn storage(path: &Path) -> Storage {
    let config =
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let handles =
        SqliteHandles::open_read_only(config, installed::BINDING, installed::CURSOR).unwrap();
    Storage::new(handles.storage).unwrap()
}

/// The objects `snapshot`'s head reaches, and the Store's record of each
/// one's role.
fn reached(
    path: &Path,
    snapshot: &BranchSnapshot,
) -> (Vec<ObjectId>, BTreeMap<ObjectId, ObjectRole>) {
    let roles = roles(path);
    let forms = storage(path);
    let reader = forms.reader().unwrap();
    let objects = closure(
        &mut |ids| reader.read_objects_within(ids, usize::MAX).unwrap(),
        snapshot.effective_root,
        &roles,
        InodeScope::from_object(snapshot.scope),
    );
    (objects, roles)
}

/// The chunk objects of `snapshot`'s head, read from the installed Store.
fn chunks(path: &Path, snapshot: &BranchSnapshot) -> Vec<(ObjectId, Vec<u8>)> {
    let (objects, roles) = reached(path, snapshot);
    let ids: Vec<ObjectId> = objects
        .into_iter()
        .filter(|id| roles[id] == ObjectRole::Chunk)
        .collect();
    let forms = storage(path);
    let reader = forms.reader().unwrap();
    let bytes = reader.read_objects_within(&ids, usize::MAX).unwrap();
    ids.into_iter().zip(bytes).collect()
}

/// The chunk object whose bytes hold `needle`.
fn chunk_holding(chunks: &[(ObjectId, Vec<u8>)], needle: &[u8]) -> ObjectId {
    chunks
        .iter()
        .find_map(|(id, bytes)| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle)
                .then_some(*id)
        })
        .unwrap_or_else(|| panic!("no chunk holds {needle:?}"))
}

/// One pack of the Store file: its id and its bytes.
struct Pack(i64, Vec<u8>);

/// Runs `change` on the Store's pack rows behind its own guard: a published
/// pack may not change, so the guard is dropped and put back as it was, in
/// one transaction, and the Store's schema stays what it recorded.
fn unguarded(path: &Path, change: impl FnOnce(&rusqlite::Connection)) {
    let connection = rusqlite::Connection::open(path).unwrap();
    let guard: String = connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='pack_immutable_update'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute_batch("BEGIN; DROP TRIGGER pack_immutable_update;")
        .unwrap();
    change(&connection);
    connection
        .execute_batch(&format!("{guard}; COMMIT;"))
        .unwrap();
}

/// Changes one byte of `needle` in the pack that holds it verbatim, as a
/// damaged Store file meets a reader: the record stays where it was, names
/// the same object and keeps its length. The pack's digest is left as it
/// was, so it no longer matches the pack.
fn damage(path: &Path, needle: &[u8]) -> Pack {
    let mut changed = Vec::new();
    unguarded(path, |connection| {
        let packs = {
            let mut statement = connection
                .prepare("SELECT pack_id, body FROM pack")
                .unwrap();
            let packs = statement
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .unwrap();
            packs.map(|row| row.unwrap()).collect::<Vec<_>>()
        };
        for (id, mut body) in packs {
            let Some(at) = body
                .windows(needle.len())
                .position(|window| window == needle)
            else {
                continue;
            };
            body[at] ^= 0xff;
            connection
                .execute(
                    "UPDATE pack SET body = ?1 WHERE pack_id = ?2",
                    rusqlite::params![body, id],
                )
                .unwrap();
            changed.push(Pack(id, body));
        }
    });
    assert_eq!(
        changed.len(),
        1,
        "the needle is stored verbatim in one pack"
    );
    changed.pop().unwrap()
}

/// Makes the pack's own digest agree with its changed bytes, so that the
/// Store opens and the object's identity is what refuses them.
fn agree(path: &Path, pack: &Pack) {
    let digest = ObjectKey::for_bytes(&pack.1);
    unguarded(path, |connection| {
        connection
            .execute(
                "UPDATE pack SET digest = ?1 WHERE pack_id = ?2",
                rusqlite::params![digest.as_bytes().to_vec(), pack.0],
            )
            .unwrap();
    });
}

/// The objects the Store holds in pack `id`, each with its group.
fn pack_members(path: &Path, id: i64) -> Vec<(ObjectId, usize)> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut statement = connection
        .prepare("SELECT object_id, group_number FROM object_location WHERE pack_id = ?1")
        .unwrap();
    statement
        .query_map([id], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (id, group) = row.unwrap();
            (ObjectId::from_bytes(&id).unwrap(), group as usize)
        })
        .collect()
}

#[test]
fn every_record_form_reads_cold_through_the_ports_to_its_own_identity() {
    let (fixture, snapshot) = committed("verified-reads");
    let path = &fixture.config.path;

    // Storage over the installed file: the head's whole closure, and the
    // record forms rebuilding it took.
    let (objects, roles) = reached(path, &snapshot);
    let mut kinds = HashMap::new();
    for id in &objects {
        *kinds.entry(roles[id]).or_insert(0) += 1;
    }
    println!(
        "VERIFIED_READS closure {} objects by role: {kinds:?}",
        objects.len()
    );
    assert_eq!(kinds[&ObjectRole::WholeFile], SMALL as u64 + 2);
    assert!(kinds[&ObjectRole::Chunk] > (6 * MIB / MAXIMUM_CHUNK_BYTES) as u64);
    for role in [
        ObjectRole::InodeLeaf,
        ObjectRole::DirectoryLeaf,
        ObjectRole::ExtentLeaf,
    ] {
        assert!(kinds.contains_key(&role), "{role:?}");
    }
    let forms = storage(path);
    let reader = forms.reader().unwrap();
    reader.read_objects_within(&objects, usize::MAX).unwrap();
    let pooled = reader.pooled_read_counters();
    let walked = forms.diagnostics();
    println!(
        "VERIFIED_READS objects={} leaves={} leaf_edges={} pages={} page_edges={} page_programs={} \
         branches={} branch_programs={} delta_roots={}",
        objects.len(),
        pooled.leaf_requests,
        pooled.chain_edges,
        pooled.page_requests,
        pooled.page_chain_edges,
        pooled.page_delta_applies,
        pooled.branch_requests,
        pooled.branch_delta_applies,
        walked.chain_unhinted_roots,
    );
    assert!(pooled.leaf_requests > 0, "pooled inode leaves");
    assert!(
        pooled.page_delta_applies > 0,
        "directory or extent programs"
    );
    assert!(walked.chain_unhinted_roots > 0, "delta records");

    // Cold through the ports: every one of them reads back to its own id
    // without falling back to the default `read_verified_*` re-hash.
    let service = open(&fixture, "overlay-cold.sqlite");
    let client = service.store.ports(snapshot.scope).client();
    let mut canonical = 0_u64;
    for batch in objects.chunks(256) {
        let values = client.read_canonical_batch(batch).unwrap();
        for (id, bytes) in batch.iter().zip(values) {
            assert_eq!(ObjectId::for_bytes(&bytes), *id);
            canonical += bytes.len() as u64;
        }
    }
    let cold = service.store.cache_work().unwrap();
    assert_eq!(
        (
            cold.cache_misses,
            cold.authenticated_bytes,
            cold.default_verified_fallbacks,
        ),
        (objects.len() as u64, canonical, 0),
        "cold batch reads through StorePorts must not fall back to default verify"
    );
    service.close().unwrap();

    // Cold through a base view: ordinary reads, sibling prefetch, chunked
    // read-ahead, and delta-chain reads must all stay off the default fallback.
    let service = open(&fixture, "overlay-reads.sqlite");
    let (base, ports) = view(&service, &snapshot);
    let root = base.root().root_inode().serial();
    let (dir, files) = small_files(&base, root);
    let added = base.child(dir, &name("new")).unwrap().serial;
    let large_serial = base.child(root, &name("large.bin")).unwrap().serial;
    let edited_serial = base.child(root, &name("edited.txt")).unwrap().serial;
    let before = service.store.cache_work().unwrap();
    for (n, (serial, _)) in files.iter().enumerate() {
        assert_eq!(read(&base, *serial, 0, 4096), small(n));
    }
    assert_eq!(read(&base, added, 0, 4096), ADDED);
    let after = service.store.cache_work().unwrap();
    println!(
        "VERIFIED_READS small: upstream_batches={} cache_misses={}",
        after.upstream_batches - before.upstream_batches,
        after.cache_misses - before.cache_misses
    );
    // The files behind each demanded one came in its batch: far fewer
    // demands than files.
    assert!(
        after.upstream_batches - before.upstream_batches <= SMALL as u64 / 2,
        "a sibling prefetch behind each demand"
    );
    let before = after;
    assert_eq!(sequential(&base, large_serial), large());
    let after = service.store.cache_work().unwrap();
    println!(
        "VERIFIED_READS large: upstream_batches={} cache_misses={} authenticated_bytes={}",
        after.upstream_batches - before.upstream_batches,
        after.cache_misses - before.cache_misses,
        after.authenticated_bytes - before.authenticated_bytes
    );
    // 48 windows, fetched 8 MiB ahead: a handful of demands, not a wave
    // per window.
    assert!(after.upstream_batches - before.upstream_batches < 16);
    assert_eq!(read(&base, edited_serial, 0, 4096), edited(REPLACED));
    assert_eq!(
        service
            .store
            .cache_work()
            .unwrap()
            .default_verified_fallbacks,
        0,
        "BaseView mount reads (demand, read-ahead, sibling prefetch) fell back to default verify"
    );

    // Negative control: a wrapper forwarding only plain-byte reads triggers
    // the default verify fallback on both batch and sibling paths and surfaces
    // it in `ClientWork::default_verified_fallbacks`.
    struct BytesOnly(Arc<StorePorts>);
    impl AuthenticatedObjects for BytesOnly {
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            self.0.read_canonical_batch(ids)
        }
    }
    impl layerfs_vfs::SiblingReads for BytesOnly {
        fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
            self.0.read_siblings(ids)
        }
    }
    impl layerfs_vfs::FileLengths for BytesOnly {
        fn file_length(&self, id: ObjectId) -> layerfs_vfs::WorkspaceResult<u64> {
            layerfs_vfs::FileLengths::file_length(self.0.as_ref(), id)
        }
        fn file_lengths(&self, ids: &[ObjectId]) -> layerfs_vfs::WorkspaceResult<Vec<u64>> {
            layerfs_vfs::FileLengths::file_lengths(self.0.as_ref(), ids)
        }
    }
    let wrapped = Arc::new(BytesOnly(ports));
    let fallback_client = layerfs_vfs::CanonicalClient::with_lengths(
        wrapped.clone(),
        wrapped.clone(),
        4 * 1024 * 1024,
    )
    .with_sibling_reads(wrapped);
    let sample = &objects[..objects.len().min(4)];
    assert_eq!(
        fallback_client.read_canonical_batch(sample).unwrap().len(),
        sample.len()
    );
    assert_eq!(
        fallback_client
            .diagnostics()
            .unwrap()
            .default_verified_fallbacks,
        sample.len() as u64,
        "plain-byte batch wrapper must increment ClientWork::default_verified_fallbacks"
    );
    let sibling_cache = Arc::new(layerfs_vfs::CanonicalCache::new(4 * 1024 * 1024));
    let sibling_wrapped = Arc::new(BytesOnly(service.store.ports(snapshot.scope)));
    let sibling_client = layerfs_vfs::CanonicalClient::with_cache(
        sibling_wrapped.clone(),
        Some(sibling_wrapped.clone()),
        sibling_cache.clone(),
    )
    .with_sibling_reads(sibling_wrapped);
    let sibling_base = checked_base(Arc::new(sibling_client), &snapshot).unwrap();
    let (_, fallback_files) = small_files(&sibling_base, root);
    let before_siblings = sibling_cache
        .diagnostics()
        .unwrap()
        .default_verified_fallbacks;
    for (n, (serial, _)) in fallback_files.iter().take(2).enumerate() {
        assert_eq!(read(&sibling_base, *serial, 0, 4096), small(n));
    }
    assert!(
        sibling_cache
            .diagnostics()
            .unwrap()
            .default_verified_fallbacks
            > before_siblings,
        "plain-byte sibling wrapper must increment ClientWork::default_verified_fallbacks"
    );

    service.close().unwrap();
    fixture.cleanup();
}

/// An object that what an operation reads ahead cannot have fails apart from
/// it; its own first failure stays its answer, and so does a guess's that was
/// the whole demand's.
#[test]
fn a_failed_guess_is_not_its_operations_failure() {
    let (fixture, snapshot) = committed("verified-guess");
    let service = open(&fixture, "overlay-guess.sqlite");
    let ports = service.store.ports(snapshot.scope);
    let absent = [ObjectId::for_bytes(b"no object of this Store")];
    let guessing = ports.guessing().unwrap();
    let refused = guessing.read_canonical_batch(&absent);
    assert_eq!(refused, Err(ContentError::MissingObject));
    let own = ports.client();
    let present = [snapshot.effective_root];
    assert_eq!(own.read_canonical_batch(&present).unwrap().len(), 1);
    assert_eq!(own.read_canonical_batch(&absent), refused);
    let after = own.read_canonical_batch(&[ObjectId::for_bytes(b"another one")]);
    assert_eq!(after, refused);
    let ports = service.store.ports(snapshot.scope);
    let guessing = ports.guessing().unwrap();
    // A whole-demand failure: no reader may begin a demand from here on.
    service.store.stop_reads();
    assert!(ports.failure().unwrap().is_none());
    guessing.read_canonical_batch(&absent).unwrap_err();
    assert!(!ports.failure().unwrap().unwrap().object_owned());
    service.close().unwrap();
    fixture.cleanup();
}

#[test]
fn a_pack_byte_changed_under_an_object_is_refused_and_never_cached() {
    let (fixture, snapshot) = committed("verified-damaged");
    let path = &fixture.config.path;
    let bytes = large();
    let chunks = chunks(path, &snapshot);
    let changed = chunk_holding(&chunks, &bytes[CHANGED..CHANGED + 64]);
    let sound = chunk_holding(&chunks, &bytes[..64]);
    let ids: Vec<ObjectId> = chunks.into_iter().map(|(id, _)| id).collect();

    // A pack that no longer matches its own digest: its objects are refused
    // when they are read, and nothing of them is kept.
    let small_pack = damage(path, &small(3));
    let service = open(&fixture, "overlay-unrepaired.sqlite");
    let (base, ports) = view(&service, &snapshot);
    let root = base.root().root_inode().serial();
    let (_, files) = small_files(&base, root);
    let before = held(&service);
    let refused = window(&base, files[3].0, 0).unwrap_err();
    println!("VERIFIED_READS pack without its digest: {refused}");
    assert!(
        matches!(refused, ContentError::ProviderFailure { .. }),
        "{refused}"
    );
    assert_eq!(held(&service), before);
    assert!(!cached(&ports, files[3].1));
    service.close().unwrap();

    // With each pack's digest agreeing with its changed bytes, the changed
    // objects stay where their records name them: the object's identity is
    // what refuses them. A small file: the read behind which its sibling
    // batch runs goes through, the sound siblings of that batch are kept and
    // served from the cache; the changed file's own demand is refused and
    // keeps nothing.
    agree(path, &small_pack);
    let large_pack = damage(path, &bytes[CHANGED..CHANGED + 64]);
    agree(path, &large_pack);
    let service = open(&fixture, "overlay-damaged.sqlite");
    let (base, ports) = view(&service, &snapshot);
    let root = base.root().root_inode().serial();
    let (_, files) = small_files(&base, root);
    let (changed_serial, changed_file) = files[3];
    assert_eq!(read(&base, files[0].0, 0, 4096), small(0));
    assert_eq!(read(&base, files[1].0, 0, 4096), small(1));
    assert!(!cached(&ports, changed_file));
    let after_batch = service.store.cache_work().unwrap();
    for n in [2, 4, 5] {
        assert_eq!(read(&base, files[n].0, 0, 4096), small(n));
    }
    assert_eq!(
        service.store.cache_work().unwrap().upstream_batches,
        after_batch.upstream_batches,
        "the sound siblings were kept"
    );
    let before = held(&service);
    let refused = window(&base, changed_serial, 0).unwrap_err();
    println!("VERIFIED_READS small file refused: {refused}");
    assert_eq!(refused, INTEGRITY);
    assert_eq!(held(&service), before);
    assert!(!cached(&ports, changed_file));

    // The large file: the read-ahead whose batch holds the changed chunk
    // (the first step behind the reads, past the 2 MiB the read that
    // continues the stream fetched itself) runs under custody of its own
    // (#413). It is refused and counted, none of its batch is kept, and the
    // reads are served from their own demand.
    let (base, ports) = view(&service, &snapshot);
    let large_serial = base.child(root, &name("large.bin")).unwrap().serial;
    assert_eq!(
        window(&base, large_serial, 0).unwrap(),
        bytes[..READ as usize]
    );
    let kept = held_chunks(&ports, &ids);
    let failures = service.store.cache_work().unwrap().read_ahead_failures;
    assert_eq!(
        window(&base, large_serial, READ as usize).unwrap(),
        bytes[READ as usize..2 * READ as usize]
    );
    // The read-ahead keeps no chunk, so this count holds however far it got.
    let served = held_chunks(&ports, &ids);
    assert!(served > kept, "the read kept its own chunks");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let work = loop {
        let work = service.store.cache_work().unwrap();
        if work.read_ahead_failures > failures {
            break work;
        }
        assert!(std::time::Instant::now() < deadline, "{work:?}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    println!(
        "VERIFIED_READS read-ahead refused under its own custody: {}",
        work.read_ahead_failures - failures
    );
    assert_eq!(work.read_ahead_failures, failures + 1);
    assert_eq!(
        held_chunks(&ports, &ids),
        served,
        "none of the refused batch is kept"
    );

    // Reading on, a window at a time in a fresh operation each: every other
    // window reads right; the window holding the changed chunk is refused
    // again and keeps nothing.
    let (mut served, mut refused) = (0, Vec::new());
    for offset in (2 * READ as usize..bytes.len()).step_by(READ as usize) {
        let end = (offset + READ as usize).min(bytes.len());
        let (base, _) = view(&service, &snapshot);
        let serial = base
            .child(base.root().root_inode().serial(), &name("large.bin"))
            .unwrap()
            .serial;
        match window(&base, serial, offset) {
            Ok(piece) => {
                assert_eq!(piece, bytes[offset..end], "window at {offset}");
                served += 1;
            }
            Err(error) => {
                assert_eq!(error, INTEGRITY, "window at {offset}");
                refused.push(offset);
            }
        }
    }
    println!("VERIFIED_READS large windows: served={served} refused={refused:?}");
    let at = |offset: usize| offset / READ as usize;
    // One window meets the changed chunk, or two when it straddles their
    // boundary.
    assert!((1..=2).contains(&refused.len()), "{refused:?}");
    assert!(
        refused.contains(&(at(CHANGED) * READ as usize)),
        "{refused:?}"
    );
    assert!(
        refused
            .iter()
            .all(|offset| at(*offset).abs_diff(at(CHANGED)) <= 1),
        "{refused:?}"
    );
    let (_, ports) = view(&service, &snapshot);
    assert!(
        cached(&ports, sound),
        "the chunks before the change were kept"
    );
    assert!(!cached(&ports, changed), "the changed chunk was never kept");
    service.close().unwrap();
    fixture.cleanup();
}

/// One demand for every object of a chunk pack of several groups whose
/// digest agrees with a changed byte: the changed object's identity refuses
/// the demand, and nothing of that object reaches the cache.
#[test]
fn a_complete_chunk_pack_batch_is_refused_by_the_changed_objects_identity() {
    let (fixture, snapshot) = committed("verified-chunk-pack");
    let path = &fixture.config.path;
    let bytes = large();
    let chunks = chunks(path, &snapshot);
    let changed = chunk_holding(&chunks, &bytes[CHANGED..CHANGED + 64]);
    let pack = damage(path, &bytes[CHANGED..CHANGED + 64]);
    agree(path, &pack);
    let header = layerfs_storage::pack::layout::parse_header(&pack.1).unwrap();
    assert_eq!(header.lane, PackLane::Chunk);
    assert!(header.group_count > 1, "a pack of several groups");
    assert!(
        pack.1.len() > layerfs_storage::port::PACK_READ_PREFIX_BYTES,
        "above the small-pack arm"
    );
    let members = pack_members(path, pack.0);
    assert_eq!(
        members
            .iter()
            .map(|(_, group)| *group)
            .collect::<BTreeSet<_>>(),
        (0..header.group_count).collect(),
        "one demand for every group of the pack"
    );
    assert!(members.iter().any(|(id, _)| *id == changed));
    let ids: Vec<ObjectId> = members.into_iter().map(|(id, _)| id).collect();

    let service = open(&fixture, "overlay-chunk-pack.sqlite");
    let ports = service.store.ports(snapshot.scope);
    let before = service
        .store
        .cache_work()
        .unwrap()
        .default_verified_fallbacks;
    assert_eq!(
        ports.client().read_canonical_batch(&ids).unwrap_err(),
        INTEGRITY
    );
    let after = service.store.cache_work().unwrap();
    assert_eq!(after.default_verified_fallbacks, before);
    let reader = service
        .store
        .reader_storage_diagnostics(0)
        .expect("control reader opened");
    assert_eq!(reader.whole_selected, 0);
    assert_eq!(reader.whole_due_density, 0);
    assert_eq!(reader.range_selected, 1);
    assert!(!cached(&ports, changed));
    service.close().unwrap();
    fixture.cleanup();
}

#[test]
fn speculative_errors_become_store_failures_only_when_demanded() {
    use layerfs_vfs::FileLengths;
    let (fixture, snapshot) = committed("deferred-directory-errors");
    let service = open(&fixture, "overlay-deferred.sqlite");
    let (base, ports) = view(&service, &snapshot);
    let (_, files) = small_files(&base, base.root().root_inode().serial());
    let good = files[0].1;
    let missing = ObjectId::for_bytes(b"absent sibling");
    let lengths = ports.sibling_lengths(&[missing, good], good).unwrap();
    assert_eq!(lengths, vec![None, Some(small(0).len() as u64)]);
    assert!(ports.failure().unwrap().is_none());
    let mut batch = ports.read_ahead_verified(&[good, missing]).unwrap();
    assert!(batch[0].is_ok());
    let raise = batch.pop().unwrap().err().unwrap();
    assert!(ports.failure().unwrap().is_none());
    assert_eq!(raise(), ContentError::MissingObject);
    let failure = ports.failure().unwrap().unwrap();
    assert_eq!(failure.object_demand(), ContentError::MissingObject);
    assert!(ports.read_siblings_verified(&[good]).is_err());
    assert!(Arc::ptr_eq(&failure, &ports.failure().unwrap().unwrap()));
    let demanded = service.store.ports(snapshot.scope);
    assert!(demanded.sibling_lengths(&[good, missing], missing).is_err());
    assert_eq!(
        demanded.failure().unwrap().unwrap().object_demand(),
        ContentError::MissingObject
    );
    service.close().unwrap();
}
