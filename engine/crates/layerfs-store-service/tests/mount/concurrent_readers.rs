//! Mounted SQLite Workspace reads stay uncontended on 1 reader when serial,
//! lazily spill across bounded auxiliary SQLite readers when concurrent threads
//! contend on cold data, and close every auxiliary connection cleanly at unmount.
use crate::{installed, support};

use layerfs_content::{object::inode_leaf::InodeKind, AuthenticatedObjects, ObjectId};
use layerfs_history::WorkspaceId;
use layerfs_persistence::{SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::{
    location::{InodeValueRow, LocatedObject, SignatureRow},
    port::{
        AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
        PersistenceError, Publication, Published, PublishedPack, Reserve, Reserved,
    },
    ReservationBlocks, Storage, StoragePolicy,
};
use layerfs_store_service::{
    filesystem::text::window,
    store::{PortError, ReadAdmissionError, ReaderFactory, Store, StoreReader},
};
use layerfs_vfs::SiblingReads;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use support::Fixture;

const THREADS: usize = 8;
const FILES_PER_THREAD: usize = 8;
const FILE_BYTES: usize = 64 * 1024;

fn incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((state >> 32) as u8);
    }
    out
}

#[test]
fn sequential_mounted_reads_keep_single_workspace_reader() {
    let fixture = Fixture::new("seq-single-reader", |source| {
        for f in 0..12usize {
            std::fs::write(
                source.join(format!("f{f:02}.bin")),
                incompressible(f as u64, 8192),
            )
            .unwrap();
        }
        12
    });
    let store = &fixture.service.store;
    let args = SdkValue::map([
        ("project", SdkValue::text("installed")),
        ("branch", SdkValue::text("main")),
    ]);
    let (stack, control, snap) =
        layerfs_store_service::families::args::snapshot(store, &args).unwrap();
    let mut roots = Vec::new();
    window::walk(&control, &snap, "/", |_, entry| {
        if entry.value.kind == InodeKind::RegularFile {
            roots.push(entry.value.content_root);
        }
        Ok(true)
    })
    .unwrap();
    assert_eq!(roots.len(), 12);

    let expected = control.read_canonical_batch(&roots).unwrap();
    let lengths = control.file_lengths(&roots).unwrap();
    let canonical = control.canonical_lengths(&roots).unwrap();

    let workspace = WorkspaceId::from_authority([11; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    assert_eq!(store.read_handles(), 2);
    let opened_at_mount = store.reuse_work().readers_opened;

    let ports = store.ports_for(stack.scope, workspace);
    assert_eq!(ports.read_canonical_batch(&roots).unwrap(), expected);
    assert_eq!(ports.file_lengths(&roots).unwrap(), lengths);
    assert_eq!(ports.canonical_lengths(&roots).unwrap(), canonical);
    let siblings = ports.read_siblings(&roots[..4]).unwrap();
    assert_eq!(siblings.len(), 4);
    for (got, want) in siblings.into_iter().zip(&expected[..4]) {
        assert_eq!(got.unwrap(), *want);
    }

    assert_eq!(
        store.read_handles(),
        2,
        "uncontended reads must stay on 1 primary"
    );
    assert_eq!(store.reuse_work().readers_opened, opened_at_mount);

    store.close_reader(workspace).unwrap();
    assert_eq!(store.read_handles(), 1);
    assert!(ports.read_canonical_batch(&roots[..1]).is_err());
    assert_eq!(store.read_handles(), 1);
    assert!(store.reader_failures().is_empty());
    drop((ports, control));
    fixture.cleanup();
}

#[test]
fn concurrent_mounted_cold_reads_expand_sqlite_readers_and_release_cleanly() {
    let total_files = THREADS * FILES_PER_THREAD;
    let fixture = Fixture::new("concurrent-aux-readers", |source| {
        for i in 0..total_files {
            std::fs::write(
                source.join(format!("blob-{i:03}.bin")),
                incompressible(1000 + i as u64, FILE_BYTES),
            )
            .unwrap();
        }
        total_files
    });
    let store = &fixture.service.store;
    let args = SdkValue::map([
        ("project", SdkValue::text("installed")),
        ("branch", SdkValue::text("main")),
    ]);
    let (stack, control, snap) =
        layerfs_store_service::families::args::snapshot(store, &args).unwrap();
    let mut entries = Vec::new();
    window::walk(&control, &snap, "/", |_, entry| {
        if entry.value.kind == InodeKind::RegularFile {
            entries.push(entry.value.content_root);
        }
        Ok(true)
    })
    .unwrap();
    assert_eq!(entries.len(), total_files);

    let expected_bodies = control.read_canonical_batch(&entries).unwrap();
    let expected_lengths = control.file_lengths(&entries).unwrap();
    let expected_canonical = control.canonical_lengths(&entries).unwrap().unwrap();

    let workspace = WorkspaceId::from_authority([12; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    let opens_before = store.reuse_work().readers_opened;
    assert_eq!(store.read_handles(), 2);

    let max_total = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8);
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut workers = Vec::with_capacity(THREADS);
    for tid in 0..THREADS {
        let store = store.clone();
        let scope = stack.scope;
        let slice = entries[tid * FILES_PER_THREAD..(tid + 1) * FILES_PER_THREAD].to_vec();
        let want_bodies =
            expected_bodies[tid * FILES_PER_THREAD..(tid + 1) * FILES_PER_THREAD].to_vec();
        let want_lengths =
            expected_lengths[tid * FILES_PER_THREAD..(tid + 1) * FILES_PER_THREAD].to_vec();
        let want_canonical =
            expected_canonical[tid * FILES_PER_THREAD..(tid + 1) * FILES_PER_THREAD].to_vec();
        let barrier = barrier.clone();
        workers.push(thread::spawn(move || {
            let ports = store.ports_for(scope, workspace);
            barrier.wait();
            assert_eq!(ports.file_lengths(&slice).unwrap(), want_lengths);
            assert_eq!(
                ports.canonical_lengths(&slice).unwrap().unwrap(),
                want_canonical
            );
            assert_eq!(ports.read_canonical_batch(&slice).unwrap(), want_bodies);
            for (got, want) in ports
                .read_siblings(&slice)
                .unwrap()
                .into_iter()
                .zip(&want_bodies)
            {
                assert_eq!(got.unwrap(), *want);
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }

    let handles = store.read_handles();
    let opens_after = store.reuse_work().readers_opened;
    assert!(
        handles > 2 && handles <= 1 + max_total,
        "expected lazy auxiliary SQLite readers within 1..={max_total}, got total handles {handles}"
    );
    assert_eq!(opens_after - opens_before, (handles - 2) as u64);

    store.close_reader(workspace).unwrap();
    assert_eq!(store.read_handles(), 1);
    let work = store.read_work();
    assert_eq!((work.quarantined, work.opening_failures), (0, 0));
    assert!(store.reader_failures().is_empty());

    let retained = store.ports_for(stack.scope, workspace);
    let refusal = retained.read_canonical_batch(&entries[..1]).unwrap_err();
    assert!(
        format!("{refusal}").contains("no Store readers")
            || format!("{refusal}").contains("Store reader stopped"),
        "unexpected refusal after close: {refusal}"
    );
    let remount_err = store.mount_reader(workspace).map(|_| ()).err();
    assert!(remount_err.is_none());
    // Ensure a retained pre-close `StorePorts` cannot read or reopen either.
    let active_ports = store.ports_for(stack.scope, workspace);
    store.close_reader(workspace).unwrap();
    let err = active_ports.file_lengths(&entries[..1]).unwrap_err();
    assert!(matches!(
        &*err,
        PortError::ReadAdmission(ReadAdmissionError::Stopped)
    ));
    assert_eq!(store.read_handles(), 1);

    drop((control, retained, active_ports));
    fixture.cleanup();
}

type HookResult = Result<(), PersistenceError>;

struct Hooks {
    live_handles: AtomicUsize,
    factory_calls: AtomicUsize,
    on_open: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    on_locate: Option<Arc<dyn Fn(usize) -> HookResult + Send + Sync>>,
}

struct WrappedPack {
    inner: Arc<dyn PackPersistence>,
    index: usize,
    hooks: Arc<Hooks>,
}

impl PackPersistence for WrappedPack {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        if let Some(hook) = &self.hooks.on_locate {
            hook(self.index)?;
        }
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        self.inner.publication_pack_cost(pack)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.inner.publish(batch)
    }
}

struct DetHarness {
    host: installed::Fixture,
    store: Arc<Store>,
    hooks: Arc<Hooks>,
    scope: ObjectId,
    oid: ObjectId,
    want: Vec<u8>,
}

impl DetHarness {
    fn new(
        label: &str,
        shared: bool,
        on_open: Option<Arc<dyn Fn(usize) + Send + Sync>>,
        on_locate: Option<Arc<dyn Fn(usize) -> HookResult + Send + Sync>>,
    ) -> Self {
        let host = installed::Fixture::new(2, label);
        let config = host
            .config
            .clone()
            .with_sqlite_profile(SqlitePersistenceProfile::Normal);
        let writer =
            SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
                .unwrap();
        let hooks = Arc::new(Hooks {
            live_handles: AtomicUsize::new(0),
            factory_calls: AtomicUsize::new(0),
            on_open,
            on_locate,
        });
        let hooks_f = hooks.clone();
        let factory: ReaderFactory = Arc::new(move |index| {
            hooks_f.factory_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(open_hook) = &hooks_f.on_open {
                open_hook(index);
            }
            let read = SqliteHandles::open_read_only(
                config.clone(),
                installed::BINDING,
                installed::CURSOR,
            )?;
            if index != 0 {
                read.enable_read_mmap(2_147_418_112)?;
            }
            let persistence: Arc<dyn PackPersistence> = Arc::new(WrappedPack {
                inner: read.storage,
                index,
                hooks: hooks_f.clone(),
            });
            hooks_f.live_handles.fetch_add(1, Ordering::SeqCst);
            let live_drop = hooks_f.clone();
            Ok(
                StoreReader::new(Storage::new(persistence)?, Arc::new(read.history)).on_close(
                    move || {
                        live_drop.live_handles.fetch_sub(1, Ordering::SeqCst);
                    },
                ),
            )
        });
        let store = Arc::new(if shared {
            Store::with_shared_readers(
                writer.storage,
                Arc::new(writer.history),
                factory,
                0,
                ReservationBlocks::default(),
                8,
            )
            .unwrap()
        } else {
            let control = factory(0).unwrap();
            Store::new(
                writer.storage,
                Arc::new(writer.history),
                control,
                factory,
                0,
                ReservationBlocks::default(),
                8,
            )
            .unwrap()
        });
        let args = SdkValue::map([
            ("project", SdkValue::text("installed")),
            ("branch", SdkValue::text("main")),
        ]);
        let (stack, control_ports, snap) =
            layerfs_store_service::families::args::snapshot(&store, &args).unwrap();
        let scope = stack.scope;
        let mut oids = Vec::new();
        window::walk(&control_ports, &snap, "/", |_, entry| {
            if entry.value.kind == InodeKind::RegularFile {
                oids.push(entry.value.content_root);
            }
            Ok(true)
        })
        .unwrap();
        let oid = oids[0];
        let want = control_ports
            .read_canonical_batch(&[oid])
            .unwrap()
            .pop()
            .unwrap();
        Self {
            host,
            store,
            hooks,
            scope,
            oid,
            want,
        }
    }
}

impl Drop for DetHarness {
    fn drop(&mut self) {
        self.store.stop_reads();
        let _ = std::fs::remove_dir_all(&self.host.directory);
    }
}

#[test]
fn deterministic_contended_cap_and_clean_release() {
    let max_total = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8);
    let total_threads = max_total + 3;
    let active = Arc::new((Mutex::new(0usize), Condvar::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let a = active.clone();
    let p = peak.clone();
    let r = release.clone();
    let h = DetHarness::new(
        "det-cap",
        false,
        None,
        Some(Arc::new(move |index| {
            if index == 0 {
                return Ok(());
            }
            let (lock, cv) = &*a;
            let mut count = lock.lock().unwrap();
            *count += 1;
            p.fetch_max(*count, Ordering::SeqCst);
            cv.notify_all();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !r.load(Ordering::Acquire) && Instant::now() < deadline {
                count = cv.wait_timeout(count, Duration::from_millis(10)).unwrap().0;
            }
            *count -= 1;
            Ok(())
        })),
    );

    let ws = WorkspaceId::from_authority([21; 32]).unwrap();
    h.store.mount_reader(ws).unwrap();
    let barrier = Arc::new(Barrier::new(total_threads));
    let mut workers = Vec::with_capacity(total_threads);
    for _ in 0..total_threads {
        let store = h.store.clone();
        let scope = h.scope;
        let oid = h.oid;
        let want = h.want.clone();
        let barrier = barrier.clone();
        workers.push(thread::spawn(move || {
            let ports = store.ports_for(scope, ws);
            barrier.wait();
            let got = ports.read_canonical_batch(&[oid]).unwrap();
            assert_eq!(got[0], want);
        }));
    }

    let (lock, cv) = &*active;
    let mut guard = lock.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while *guard < max_total && Instant::now() < deadline {
        guard = cv.wait_timeout(guard, Duration::from_millis(10)).unwrap().0;
    }
    let seen = *guard;
    drop(guard);
    assert_eq!(seen, max_total);
    assert_eq!(h.store.read_handles(), 1 + max_total);
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 1 + max_total);

    release.store(true, Ordering::Release);
    cv.notify_all();
    for worker in workers {
        worker.join().unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), max_total);
    h.store.close_reader(ws).unwrap();
    assert_eq!(h.store.read_handles(), 1);
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 1);
}

#[test]
fn shared_reader_store_stays_on_single_reader() {
    let entered = Arc::new(Barrier::new(2));
    let hold = Arc::new(AtomicBool::new(true));
    let e = entered.clone();
    let hd = hold.clone();
    let seen_second = Arc::new(AtomicBool::new(false));
    let s2 = seen_second.clone();
    let h = DetHarness::new(
        "det-shared",
        true,
        None,
        Some(Arc::new(move |index| {
            if index != 0 && !s2.swap(true, Ordering::SeqCst) {
                e.wait();
                while hd.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(())
        })),
    );
    let ws = WorkspaceId::from_authority([22; 32]).unwrap();
    h.store.mount_reader(ws).unwrap();
    let opens_at_mount = h.hooks.factory_calls.load(Ordering::Relaxed);

    let s = h.store.clone();
    let scope = h.scope;
    let oid = h.oid;
    let t1 = thread::spawn(move || s.ports_for(scope, ws).read_canonical_batch(&[oid]).unwrap());
    entered.wait();

    let s_b = h.store.clone();
    let t2 = thread::spawn(move || {
        s_b.ports_for(scope, ws)
            .read_canonical_batch(&[oid])
            .unwrap()
    });
    thread::sleep(Duration::from_millis(40));
    assert_eq!(h.store.read_handles(), 2);
    assert_eq!(
        h.hooks.factory_calls.load(Ordering::Relaxed),
        opens_at_mount
    );

    hold.store(false, Ordering::Release);
    assert_eq!(t1.join().unwrap()[0], h.want);
    assert_eq!(t2.join().unwrap()[0], h.want);
    h.store.close_reader(ws).unwrap();
    assert_eq!(h.store.read_handles(), 1);
    h.store.stop_reads();
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 0);
}

#[test]
fn quarantined_aux_releases_healthy_siblings_without_leak_and_stops_aux_opens() {
    let p_entered = Arc::new(Barrier::new(2));
    let p_release = Arc::new(AtomicBool::new(false));
    let pe = p_entered.clone();
    let pr = p_release.clone();
    let p_armed = Arc::new(AtomicBool::new(true));
    let pa = p_armed.clone();
    let h = DetHarness::new(
        "det-quarantine",
        false,
        None,
        Some(Arc::new(move |index| {
            if index == 1 && pa.swap(false, Ordering::SeqCst) {
                pe.wait();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !pr.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                return Ok(());
            }
            if index == 2 {
                return Err(PersistenceError::Uncertain);
            }
            Ok(())
        })),
    );
    let ws = WorkspaceId::from_authority([23; 32]).unwrap();
    h.store.mount_reader(ws).unwrap();
    // Pre-fetch on control before primary uses `on_locate` cleanly.
    let s1 = h.store.clone();
    let scope = h.scope;
    let oid = h.oid;
    let t1 = thread::spawn(move || {
        s1.ports_for(scope, ws)
            .read_canonical_batch(&[oid])
            .unwrap()
    });
    p_entered.wait();

    // Concurrent read on aux index 2 hits PersistenceError::Uncertain -> quarantined!
    let err = h
        .store
        .ports_for(scope, ws)
        .read_canonical_batch(&[oid])
        .unwrap_err();
    assert!(format!("{err}").contains("storage"), "{err}");
    let opens_after_quarantine = h.hooks.factory_calls.load(Ordering::Relaxed);

    // Another concurrent read while primary is still held must not open index 3.
    let s3 = h.store.clone();
    let t3 = thread::spawn(move || {
        s3.ports_for(scope, ws)
            .read_canonical_batch(&[oid])
            .unwrap()
    });
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        h.hooks.factory_calls.load(Ordering::Relaxed),
        opens_after_quarantine
    );

    p_release.store(true, Ordering::Release);
    assert_eq!(t1.join().unwrap()[0], h.want);
    assert_eq!(t3.join().unwrap()[0], h.want);

    let close_err = h.store.close_reader(ws).unwrap_err();
    assert!(format!("{close_err:?}").contains("UnknownOutcome"));
    let failures = h.store.reader_failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, 2);
    assert_eq!(h.store.read_work().quarantined, 1);
    // Healthy primary (index 1) was closed; only control (0) and quarantined aux (2) stay open.
    assert_eq!(h.store.read_work().readers, 2);
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 2);
}

#[test]
fn no_failover_on_definite_primary_error() {
    let h = DetHarness::new(
        "det-no-failover",
        false,
        None,
        Some(Arc::new(|index| {
            if index == 1 {
                return Err(PersistenceError::Malformed);
            }
            Ok(())
        })),
    );
    let ws = WorkspaceId::from_authority([24; 32]).unwrap();
    h.store.mount_reader(ws).unwrap();
    let opens_before = h.hooks.factory_calls.load(Ordering::Relaxed);

    let err = h
        .store
        .ports_for(h.scope, ws)
        .read_canonical_batch(&[h.oid])
        .unwrap_err();
    assert!(format!("{err}").contains("storage"), "{err}");
    assert_eq!(h.hooks.factory_calls.load(Ordering::Relaxed), opens_before);

    h.store.close_reader(ws).unwrap();
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 1);
}

#[test]
fn close_during_aux_open_closes_late_reader_immediately() {
    let open_entered = Arc::new(Barrier::new(2));
    let open_finish = Arc::new(Barrier::new(2));
    let oe = open_entered.clone();
    let of = open_finish.clone();
    let gated_open = Arc::new(AtomicBool::new(false));
    let p_entered = Arc::new(Barrier::new(2));
    let p_release = Arc::new(Barrier::new(2));
    let pe = p_entered.clone();
    let pr = p_release.clone();
    let p_once = Arc::new(AtomicBool::new(true));

    let h = DetHarness::new(
        "det-close-race",
        false,
        Some(Arc::new(move |index| {
            if index >= 2 && !gated_open.swap(true, Ordering::SeqCst) {
                oe.wait();
                of.wait();
            }
        })),
        Some(Arc::new(move |index| {
            if index == 1 && p_once.swap(false, Ordering::SeqCst) {
                pe.wait();
                pr.wait();
            }
            Ok(())
        })),
    );
    let ws = WorkspaceId::from_authority([25; 32]).unwrap();
    h.store.mount_reader(ws).unwrap();

    let s1 = h.store.clone();
    let scope = h.scope;
    let oid = h.oid;
    let t1 = thread::spawn(move || {
        s1.ports_for(scope, ws)
            .read_canonical_batch(&[oid])
            .unwrap()
    });
    p_entered.wait();

    let s2 = h.store.clone();
    let t2 = thread::spawn(move || s2.ports_for(scope, ws).read_canonical_batch(&[oid]));
    open_entered.wait();

    p_release.wait();
    assert_eq!(t1.join().unwrap()[0], h.want);

    h.store.close_reader(ws).unwrap();
    open_finish.wait();

    let err = t2.join().unwrap().unwrap_err();
    assert!(format!("{err}").contains("stopped"), "{err}");
    assert_eq!(h.store.read_handles(), 1);
    assert_eq!(h.hooks.live_handles.load(Ordering::SeqCst), 1);
}
