//! Reference collection (A3, plan A): an export configured with a small
//! reference bound walks a tree far larger than the bound, repeatedly, and
//! keeps both its own holdings and the engine's kernel entries bounded.
//! SqliteHandles of collected serials keep working (resolved again by their name);
//! a handle whose name now reaches another inode is stale; the product
//! Commit afterwards holds exactly what the client made.
use crate::client;
use crate::rig;
use client::{Client, OK, STALE};
use std::{fs, net::TcpListener, path::PathBuf, time::Duration};

const UID: u32 = 501;
const GID: u32 = 20;
const BOUND: usize = 64;
const DIRECTORIES: usize = 8;
const FILES: usize = 120;

#[test]
fn collected_leaf_handles_keep_unobserved_hard_links() {
    let source = temp("hard-links-src");
    let work = temp("hard-links-work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    fs::create_dir_all(source.join("other")).unwrap();
    fs::write(source.join("original"), b"surviving hard link").unwrap();
    fs::hard_link(source.join("original"), source.join("other/survivor")).unwrap();
    std::os::unix::fs::symlink("target", source.join("old-symlink")).unwrap();
    for index in 0..(3 * BOUND) {
        fs::write(source.join(format!("f{index}")), []).unwrap();
    }

    let mut rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    rig.lookups_held = BOUND;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (handle, attr) = client.lookup(&root, b"original").unwrap();
    let (symlink, symlink_attr) = client.lookup(&root, b"old-symlink").unwrap();
    let (other, _) = client.lookup(&root, b"other").unwrap();
    client.link(&symlink, &other, b"symlink").unwrap();
    client.remove(&other, b"symlink").unwrap();
    client.remove(&root, b"original").unwrap();
    let replacement = client.touch(&root, b"original", 0o644).unwrap();

    // The surviving regular-file name was never observed. The symlink's
    // newest remembered name was removed. Present both original handles
    // after their lookup references have been collected.
    for index in 0..(3 * BOUND) {
        client
            .lookup(&root, format!("f{index}").as_bytes())
            .unwrap();
    }
    let before = server.held();
    assert!(before.collected > 0);
    assert_eq!(client.getattr(&handle).unwrap().fileid, attr.fileid);
    assert_eq!(client.read_all(&handle, 128), b"surviving hard link");
    assert_eq!(
        client.getattr(&symlink).unwrap().fileid,
        symlink_attr.fileid
    );
    assert_eq!(client.readlink(&symlink).unwrap(), b"target");
    assert_eq!(server.held().resolved, before.resolved + 2);
    assert_ne!(handle, replacement.handle);

    client.remove(&other, b"survivor").unwrap();
    client.remove(&root, b"old-symlink").unwrap();
    assert_eq!(client.getattr(&handle).map(|_| OK), Err(STALE));
    assert_eq!(client.getattr(&symlink).map(|_| OK), Err(STALE));
    assert_eq!(client.getattr(&replacement.handle).map(|_| OK), Ok(OK));

    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&source).unwrap();
}

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-c{}-{label}", std::process::id()))
}
fn content(directory: usize, file: usize) -> Vec<u8> {
    format!("d{directory}/f{file}\n")
        .repeat(file % 7 + 1)
        .into_bytes()
}
fn kernel_entries(rig: &rig::Rig) -> u64 {
    let operation = rig.bound.operation().unwrap();
    operation.overlay().resources().unwrap().open.kernel_entries
}

#[test]
fn references_stay_bounded_and_collected_handles_resolve() {
    let source = temp("src");
    let work = temp("work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    for directory in 0..DIRECTORIES {
        let path = source.join(format!("d{directory}/inner"));
        fs::create_dir_all(&path).unwrap();
        for file in 0..FILES {
            fs::write(
                source.join(format!("d{directory}/f{file}")),
                content(directory, file),
            )
            .unwrap();
        }
        fs::write(path.join("leaf"), b"leaf\n").unwrap();
    }
    let mut rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    rig.lookups_held = BOUND;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let total = DIRECTORIES * (FILES + 3);
    // The bound is soft: the most recently used serials, the directories a
    // held serial was reached through and serials holding a descriptor are
    // never collected.
    let ceiling = BOUND + layerfs_nfs::kernel::RECENT_KEPT as usize + DIRECTORIES * 2 + 8;
    let mut first: Vec<(Vec<u8>, u64, usize, usize)> = Vec::new();
    let mut peak_held = 0;
    let mut peak_engine = 0;
    for round in 0..6 {
        for directory in 0..DIRECTORIES {
            let (dir, _) = client
                .lookup(&root, format!("d{directory}").as_bytes())
                .unwrap();
            for file in 0..FILES {
                let (handle, attr) = client.lookup(&dir, format!("f{file}").as_bytes()).unwrap();
                if round == 0 && file % 15 == 0 {
                    first.push((handle, attr.fileid, directory, file));
                }
            }
            let (inner, _) = client.lookup(&dir, b"inner").unwrap();
            client.lookup(&inner, b"leaf").unwrap();
            // Churn: a file made and removed in every directory, every round.
            let made = format!("tmp{round}");
            client.touch(&dir, made.as_bytes(), 0o644).unwrap();
            client.remove(&dir, made.as_bytes()).unwrap();
            peak_held = peak_held.max(server.held().lookups);
            peak_engine = peak_engine.max(kernel_entries(&rig));
        }
        println!(
            "ROUND {round} held={:?} engine_kernel_entries={}",
            server.held(),
            kernel_entries(&rig)
        );
    }
    assert!(peak_held <= ceiling, "export held {peak_held} > {ceiling}");
    // The engine counts the export's references (plus the root's).
    assert!(
        peak_engine <= ceiling as u64 + 2,
        "engine kernel entries {peak_engine} > {ceiling}"
    );
    assert!(
        server.held().collected as usize >= total * 5,
        "{:?}",
        server.held()
    );
    // Every early handle was collected long ago; each resolves to its file.
    for (handle, fileid, directory, file) in &first {
        let attr = client.getattr(handle).unwrap();
        assert_eq!(attr.fileid, *fileid);
        assert_eq!(client.read_all(handle, 4096), content(*directory, *file));
    }
    let resolved = server.held().resolved;
    assert!(resolved >= first.len() as u64, "{:?}", server.held());
    // A collected handle whose name was replaced by another file is stale.
    let (victim, victim_fileid, directory, file) = first[1].clone();
    for _ in 0..3 {
        // collect it again
        for other in 0..FILES {
            let (dir, _) = client.lookup(&root, b"d7").unwrap();
            client.lookup(&dir, format!("f{other}").as_bytes()).unwrap();
        }
    }
    let (dir, _) = client
        .lookup(&root, format!("d{directory}").as_bytes())
        .unwrap();
    let replacement = client.touch(&dir, b"replacement", 0o644).unwrap();
    client
        .rename(&dir, b"replacement", &dir, format!("f{file}").as_bytes())
        .unwrap();
    assert_eq!(client.getattr(&victim).map(|attr| attr.fileid), Err(STALE));
    let (now, attr) = client.lookup(&dir, format!("f{file}").as_bytes()).unwrap();
    assert_ne!(attr.fileid, victim_fileid);
    assert_eq!(now, replacement.handle);
    // `..` of a directory whose parent was collected still answers.
    let (d3, _) = client.lookup(&root, b"d3").unwrap();
    let (inner, _) = client.lookup(&d3, b"inner").unwrap();
    for other in 0..FILES {
        let (dir, _) = client.lookup(&root, b"d6").unwrap();
        client.lookup(&dir, format!("f{other}").as_bytes()).unwrap();
    }
    let (up, up_attr) = client.lookup(&inner, b"..").unwrap();
    assert_eq!(up_attr.fileid, client.getattr(&d3).unwrap().fileid);
    assert_eq!(client.getattr(&up).map(|_| OK), Ok(OK));
    // The Commit holds what the client made.
    let closed = server.close_files().unwrap();
    let done = rig.commit();
    assert!(done.history.is_some());
    println!("COMMITTED closed={closed} held={:?}", server.held());
    let view = rig.view([93; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut reader = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = reader.mnt("/");
    let (replaced, _) = reader
        .walk_to(&view_root, &format!("d{directory}/f{file}"))
        .unwrap();
    assert!(reader.read_all(&replaced, 4096).is_empty());
    let (kept, _) = reader.walk_to(&view_root, "d5/f119").unwrap();
    assert_eq!(reader.read_all(&kept, 4096), content(5, 119));
    assert_eq!(
        reader.lookup(&view_root, b"tmp0").map(|_| ()),
        Err(client::NOENT)
    );
    drop(reader);
    viewer.stop();
    rig.close_view(view);
    drop(client);
    let released = server.stop();
    println!("RELEASED {released:?}");
    assert!(released.lookups <= ceiling);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&source).unwrap();
}

fn jobs_total(work: &layerfs_daemon::OwnerWork) -> u64 {
    work.jobs.iter().sum()
}

fn sql_begins(work: &layerfs_daemon::OwnerWork) -> u64 {
    work.sql_foreground.statements[layerfs_overlay::StatementKind::Begin as usize].executions
}

#[test]
fn unmount_release_batches_100_lookups_and_descriptors_in_one_job() {
    let source = temp("batch-100-src");
    let work = temp("batch-100-work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("seed"), b"seed\n").unwrap();

    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    let dir = c.mkdir(&root, b"dir", 0o755).unwrap();
    for i in 0..78 {
        let made = c.touch(&root, format!("f{i}").as_bytes(), 0o644).unwrap();
        if i == 0 {
            // Keep one writable file open at unmount and another unlinked while open.
            assert_eq!(c.write(&made.handle, 0, b"open-payload").unwrap().0, 12);
        }
    }
    let open_unlinked = c.touch(&root, b"open-unlinked", 0o644).unwrap();
    assert_eq!(c.write(&open_unlinked.handle, 0, b"bye").unwrap().0, 3);
    c.remove(&root, b"open-unlinked").unwrap();
    // Hold one readable file descriptor on base content and one directory descriptor with cookies.
    let (seed, _) = c.lookup(&root, b"seed").unwrap();
    assert_eq!(c.read_all(&seed, 16), b"seed\n");
    for i in 0..20 {
        c.touch(&dir.handle, format!("d{i}").as_bytes(), 0o644)
            .unwrap();
    }
    let _ = c.readdir(&dir.handle, 0, 0, 256, false).unwrap();

    let held = server.held();
    assert_eq!(held.lookups, 100);
    assert!(held.files >= 3 && held.directories >= 1, "{held:?}");
    drop(c);

    let before = rig.owner_work();
    let released = server.stop();
    let after = rig.owner_work();
    let jobs = jobs_total(&after) - jobs_total(&before);
    let begins = sql_begins(&after) - sql_begins(&before);
    println!("RELEASE_100 jobs={jobs} begins={begins} released={released:?}");

    assert_eq!(released, held);
    assert_eq!(kernel_entries(&rig), 1);
    assert!(
        jobs <= 3,
        "expected O(1) jobs on unmount release, got {jobs}"
    );
    assert!(begins <= 1, "expected <= 1 SQLite Begin, got {begins}");

    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&source).unwrap();
}

#[test]
fn release_collected_batches_eviction_wave_in_one_job() {
    let source = temp("collect-wave-src");
    let work = temp("collect-wave-work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    fs::create_dir_all(&source).unwrap();
    for index in 0..120 {
        fs::File::create(source.join(format!("k{index:05}"))).unwrap();
    }

    let mut rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    rig.lookups_held = 100;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // Acquire 100 lookups cleanly without crossing the bound yet.
    for i in 0..100 {
        c.lookup(&root, format!("k{i:05}").as_bytes()).unwrap();
    }
    assert_eq!(server.held().lookups, 100);
    assert_eq!(server.held().collected, 0);

    // The 101st lookup trips collection down to three quarters (26 lookups evicted).
    let before = rig.owner_work();
    c.lookup(&root, b"k00100").unwrap();
    let after = rig.owner_work();
    let jobs = jobs_total(&after) - jobs_total(&before);
    let collected = server.held().collected;
    println!("COLLECT_WAVE collected={collected} jobs={jobs}");

    assert_eq!(collected, 26);
    assert!(
        jobs <= 2,
        "1 observe_visit + 1 forget_batch expected for {collected} collected lookups, got {jobs}"
    );

    drop(c);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&source).unwrap();
}

#[test]
fn kernel_release_and_collect_batch_65536_lookups() {
    use layerfs_nfs::kernel::{Kernel, LOOKUPS_HELD};
    use layerfs_overlay::{
        Inode, InodeKind, KernelCookieOffer, KernelDecision, KernelDirectoryAttribute,
        KernelDirectoryAttributeCandidate, KernelDirectoryAttributeScope, KernelMount, Overlay,
        ProfileConfig, Publication, StatementKind,
    };
    use layerfs_vfs::ports::mount::{
        Fence, MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply,
    };
    use layerfs_vfs::{
        BaseView, Decided, KernelDirectoryWindow, KernelMutationOutcome, KernelReadDecision,
        KernelReadOperation, KernelReadOutcome, KernelVisitRequest, KernelWindow, VisitFacts,
        WriteData,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Calls {
        forget: AtomicU64,
        forget_batch: AtomicU64,
        close_file: AtomicU64,
        close_directory: AtomicU64,
        release_mount: AtomicU64,
    }
    impl Calls {
        fn snapshot(&self) -> (u64, u64, u64, u64, u64) {
            (
                self.forget.load(Ordering::Acquire),
                self.forget_batch.load(Ordering::Acquire),
                self.close_file.load(Ordering::Acquire),
                self.close_directory.load(Ordering::Acquire),
                self.release_mount.load(Ordering::Acquire),
            )
        }
    }

    fn inode(serial: u64, kind: InodeKind) -> Inode {
        Inode {
            serial,
            kind,
            mode: if kind == InodeKind::Directory {
                0o755
            } else {
                0o644
            },
            mtime_seconds: 1,
            mtime_nanoseconds: 2,
            nlink: if kind == InodeKind::Directory { 2 } else { 1 },
            size: 0,
            inherited_cutoff: 0,
            born: 0,
            entries: 0,
            subdirs: 0,
        }
    }

    fn lookup_serial(name: &[u8]) -> u64 {
        if name == b"overflow" {
            return 65_546;
        }
        std::str::from_utf8(&name[1..]).unwrap().parse().unwrap()
    }

    struct OverlayPort {
        db: Mutex<Overlay>,
        calls: Calls,
    }
    impl OverlayPort {
        fn new(dir: &std::path::Path) -> (Arc<Self>, KernelMount) {
            let db =
                Overlay::create(&dir.join("overlay.sqlite"), ProfileConfig::default()).unwrap();
            db.open_workspace([42; 32]).unwrap();
            let mount = db.create_kernel_mount(1).unwrap();
            (
                Arc::new(Self {
                    db: Mutex::new(db),
                    calls: Calls::default(),
                }),
                mount,
            )
        }
        fn begins(&self) -> u64 {
            self.db.lock().unwrap().diagnostics().statements[StatementKind::Begin as usize]
                .executions
        }
        fn open_counts(&self) -> layerfs_overlay::OpenStateCounts {
            self.db.lock().unwrap().resources().unwrap().open
        }
    }

    struct SharedOverlayPort(Arc<OverlayPort>);
    impl MountServices for SharedOverlayPort {
        fn request(&self, _fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
            Ok(self.0.clone())
        }
    }

    fn ready_ok<'a>() -> ServiceFuture<'a, ServiceReply<()>> {
        Box::pin(std::future::ready(Ok(ServiceReply::new((), ()))))
    }

    impl RequestServices for OverlayPort {
        fn directory_visit(
            &self,
            _: KernelMount,
            _: u64,
            _: u64,
            _: u64,
            _: Option<Vec<u8>>,
            _: bool,
        ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>> {
            unreachable!()
        }
        fn directory_attributes(
            &self,
            _: KernelDirectoryAttributeScope,
            _: Vec<KernelDirectoryAttributeCandidate>,
        ) -> ServiceFuture<'_, ServiceReply<Vec<KernelDirectoryAttribute>>> {
            unreachable!()
        }
        fn publish_cookies(
            &self,
            _: KernelCookieOffer,
            _: Vec<Vec<u8>>,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            unreachable!()
        }
        fn close_directory(
            &self,
            mount: KernelMount,
            serial: u64,
            handle: u64,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            self.calls.close_directory.fetch_add(1, Ordering::AcqRel);
            self.db
                .lock()
                .unwrap()
                .close_kernel_directory(mount, serial, handle)
                .unwrap();
            ready_ok()
        }
        fn read_visit(
            &self,
            _: KernelMount,
            _: u64,
            _: Option<u64>,
            _: u64,
            _: u32,
        ) -> ServiceFuture<'_, ServiceReply<Arc<KernelWindow>>> {
            unreachable!()
        }
        fn close_file(
            &self,
            mount: KernelMount,
            serial: u64,
            handle: u64,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            self.calls.close_file.fetch_add(1, Ordering::AcqRel);
            self.db
                .lock()
                .unwrap()
                .kernel_close_file(mount, serial, handle)
                .unwrap();
            ready_ok()
        }
        fn provider_failure(&self) -> Result<Option<ServiceError>, ServiceError> {
            Ok(None)
        }
        fn failed_base_read(&self, step: ServiceError) -> ServiceError {
            step
        }
        fn observe_visit(
            &self,
            mount: KernelMount,
            request: u64,
            serial: u64,
            _: Option<u64>,
            operation: KernelReadOperation,
            _: Arc<VisitFacts>,
        ) -> ServiceFuture<'_, ServiceReply<Arc<KernelReadOutcome>>> {
            let obs = match operation {
                KernelReadOperation::Lookup { name, .. } => {
                    let target = inode(lookup_serial(name.as_bytes()), InodeKind::File);
                    let parent = inode(serial, InodeKind::Directory);
                    self.db.lock().unwrap().observe_kernel_visit(
                        mount,
                        serial,
                        None,
                        Some(name.as_bytes()),
                        |_, _| {
                            Ok(KernelDecision::Finished {
                                inode: Some(target.clone()),
                                value: KernelReadDecision::Value(Decided {
                                    inode: target.clone(),
                                    parent: Some(parent.clone()),
                                }),
                            })
                        },
                    )
                }
                KernelReadOperation::Opendir { .. } => {
                    let dir = inode(serial, InodeKind::Directory);
                    self.db
                        .lock()
                        .unwrap()
                        .opendir_kernel_visit(mount, request, serial, |_, _| {
                            Ok(KernelDecision::Finished {
                                inode: Some(dir.clone()),
                                value: KernelReadDecision::Value(Decided {
                                    inode: dir.clone(),
                                    parent: None,
                                }),
                            })
                        })
                }
                other => unreachable!("unexpected observe_visit operation: {other:?}"),
            };
            Box::pin(std::future::ready(Ok(ServiceReply::new(Arc::new(obs), ()))))
        }
        fn base(&self) -> ServiceFuture<'_, BaseView> {
            unreachable!()
        }
        fn mutate_visit(
            &self,
            _: KernelVisitRequest,
        ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
            unreachable!()
        }
        fn recognize(&self, _: u64, _: u64, data: WriteData) -> ServiceFuture<'_, WriteData> {
            Box::pin(std::future::ready(Ok(data)))
        }
        fn forget(
            &self,
            mount: KernelMount,
            serial: u64,
            count: u64,
            lookup_owner: Option<u64>,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            self.calls.forget.fetch_add(1, Ordering::AcqRel);
            self.db
                .lock()
                .unwrap()
                .kernel_forget_owner(mount, serial, count, lookup_owner)
                .unwrap();
            ready_ok()
        }
        fn forget_batch(
            &self,
            mount: KernelMount,
            forgets: Vec<(u64, u64)>,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            self.calls.forget_batch.fetch_add(1, Ordering::AcqRel);
            self.db
                .lock()
                .unwrap()
                .kernel_forget_batch(mount, &forgets)
                .unwrap();
            ready_ok()
        }
        fn release_mount(
            &self,
            mount: KernelMount,
            files: Vec<(u64, u64)>,
            directories: Vec<(u64, u64)>,
            lookups: Vec<(u64, u64)>,
        ) -> ServiceFuture<'_, ServiceReply<()>> {
            self.calls.release_mount.fetch_add(1, Ordering::AcqRel);
            self.db
                .lock()
                .unwrap()
                .release_kernel_mount(mount, &files, &directories, &lookups)
                .unwrap();
            ready_ok()
        }
        fn reserve_serial(&self) -> Result<Option<u64>, ServiceError> {
            unreachable!()
        }
        fn reply_attempted(&self, _: Publication) -> ServiceFuture<'_, ServiceReply<()>> {
            unreachable!()
        }
    }

    assert_eq!(LOOKUPS_HELD, 65_536);
    let base = temp("batch64k");
    fs::create_dir_all(&base).unwrap();
    let (port, mount) = OverlayPort::new(&base);
    let kernel = Kernel::new(Arc::new(SharedOverlayPort(port.clone())), mount, 501, 20);
    let root = kernel.root();
    drop(kernel.open_directory(root).unwrap());

    for serial in 10..65_546_u64 {
        kernel
            .lookup(root, format!("f{serial}").as_bytes())
            .map_err(|_| "lookup failed")
            .unwrap();
    }
    assert_eq!(port.calls.snapshot(), (0, 0, 0, 0, 0));
    let held = kernel.held();
    assert_eq!((held.directories, held.lookups), (1, LOOKUPS_HELD));

    // 1) One extra lookup crosses LOOKUPS_HELD (65,536) and collects 16,385 in one job.
    let begin_collect = port.begins();
    kernel
        .lookup(root, b"overflow")
        .map_err(|_| "overflow lookup failed")
        .unwrap();
    assert_eq!(port.calls.snapshot(), (0, 1, 0, 0, 0));
    assert_eq!(port.begins() - begin_collect, 0);
    assert_eq!(kernel.held().collected, 16_385);
    assert_eq!(kernel.held().lookups, 49_152);

    // 2) Refill back to exactly 65,536 held lookups and release all of them + dir in 1 job.
    for serial in 70_000..86_384_u64 {
        kernel
            .lookup(root, format!("r{serial}").as_bytes())
            .map_err(|_| "refill lookup failed")
            .unwrap();
    }
    let held_full = kernel.held();
    assert_eq!(
        (held_full.directories, held_full.lookups),
        (1, LOOKUPS_HELD)
    );
    assert_eq!(port.calls.snapshot(), (0, 1, 0, 0, 0));

    let begin_release = port.begins();
    let released = kernel.release();
    assert_eq!(released, held_full);
    assert_eq!(port.calls.snapshot(), (0, 1, 0, 0, 1));
    assert_eq!(port.begins() - begin_release, 0);
    let open = port.open_counts();
    assert_eq!((open.directory_handles, open.kernel_entries), (0, 1));
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn lookup_claim_blocks_eviction_from_forget_batch_and_releases_cleanly() {
    use crate::spy;
    use std::sync::{atomic::Ordering, mpsc, Arc};

    let source = temp("claim-collect-src");
    let work = temp("claim-collect-work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("victim"), b"victim-data").unwrap();
    for index in 0..220 {
        fs::File::create(source.join(format!("f{index:03}"))).unwrap();
    }

    let mut rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    rig.lookups_held = 80;
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let addr = server.local_addr();
    let mut c = Client::connect(addr, UID, GID);
    let root = c.mnt("/");
    let (victim_h, victim_a) = c.lookup(&root, b"victim").unwrap();
    let victim_serial = victim_a.fileid - 1;
    assert_eq!(server.held().lookups, 1);

    // Pause a repeat LOOKUP on `victim` while it holds `LookupClaim`.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    *watch.pause_lookup.lock().unwrap() = Some(spy::PauseLookup {
        name: b"victim".to_vec(),
        entered: entered_tx,
        resume: resume_rx,
    });
    let root_for_thread = root.clone();
    let repeat_thread = std::thread::spawn(move || {
        let mut client_a = Client::connect(addr, UID, GID);
        let result = client_a.lookup(&root_for_thread, b"victim").unwrap();
        drop(client_a);
        result
    });

    let held_serial = entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        held_serial,
        Some(victim_serial),
        "repeat LOOKUP must pass held serial while holding LookupClaim"
    );

    // While `LookupClaim` is held on `victim_serial`, look up 120 other files:
    // more than `lookups_held` (80) and more than `RECENT_KEPT` (64), so
    // `victim_serial` is aged past `recent` and `collect_excess` triggers N1 `forget_batch`.
    let forgets_before = watch.forgets.load(Ordering::Acquire);
    let batches_before = watch.forget_batches.lock().unwrap().len();
    let collected_before = server.held().collected;
    for index in 0..120 {
        c.lookup(&root, format!("f{index:03}").as_bytes()).unwrap();
    }
    let collected_during = server.held().collected - collected_before;
    assert!(
        collected_during > 0,
        "expected collect_excess to evict lookups during held claim"
    );
    let batches_during = watch.forget_batches.lock().unwrap()[batches_before..].to_vec();
    assert!(
        !batches_during.is_empty(),
        "expected N1 forget_batch calls during eviction wave"
    );
    assert!(
        batches_during
            .iter()
            .flatten()
            .all(|(serial, _)| *serial != victim_serial),
        "claimed serial {victim_serial} must not enter forget_batch: {batches_during:?}"
    );
    assert_eq!(
        watch.forgets.load(Ordering::Acquire) - forgets_before,
        0,
        "eviction must use forget_batch without single forget"
    );

    // Release the paused repeat LOOKUP and confirm 0 extra forgets and stable handle.
    resume_tx.send(()).unwrap();
    let (repeat_h, repeat_a) = repeat_thread.join().unwrap();
    assert_eq!(
        (repeat_h, repeat_a.fileid),
        (victim_h.clone(), victim_a.fileid)
    );
    assert_eq!(
        watch.forgets.load(Ordering::Acquire) - forgets_before,
        0,
        "completing claimed repeat LOOKUP must not issue forget(1)"
    );

    // Repeat LOOKUP after claim release still issues 0 extra forgets and keeps handle/fileid.
    let after_release_batches = watch.forget_batches.lock().unwrap().len();
    let (again_h, again_a) = c.lookup(&root, b"victim").unwrap();
    assert_eq!((again_h, again_a.fileid), (victim_h, victim_a.fileid));
    assert_eq!(
        watch.forgets.load(Ordering::Acquire) - forgets_before,
        0,
        "repeat LOOKUP after claim release must not issue forget(1)"
    );
    assert_eq!(
        watch.forget_batches.lock().unwrap().len(),
        after_release_batches
    );

    // Once the claim is released, aging `victim` past `RECENT_KEPT` and triggering
    // collection must evict it cleanly (no leaked claim / pin).
    let before_evict_batches = watch.forget_batches.lock().unwrap().len();
    for index in 120..220 {
        c.lookup(&root, format!("f{index:03}").as_bytes()).unwrap();
    }
    let after_evict_batches = watch.forget_batches.lock().unwrap()[before_evict_batches..].to_vec();
    let victim_evictions = after_evict_batches
        .iter()
        .flatten()
        .filter(|(serial, _)| *serial == victim_serial)
        .count();
    assert_eq!(
        victim_evictions, 1,
        "released victim serial {victim_serial} must be evicted once: {after_evict_batches:?}"
    );
    assert_eq!(
        watch.forgets.load(Ordering::Acquire) - forgets_before,
        0,
        "no single forget should be issued"
    );

    let held_before_stop = server.held();
    drop(c);
    let released = server.stop();
    assert_eq!(released.lookups, held_before_stop.lookups);
    assert_eq!(released.collected, held_before_stop.collected);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&source).unwrap();
}
