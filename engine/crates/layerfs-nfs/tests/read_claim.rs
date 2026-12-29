//! NFS cache retirement must preserve in-flight data visits, while
//! stateless READ without an open descriptor skips implicit OpenFile.
#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "support/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "support/spy.rs"]
mod spy;

use client::{Client, NOENT, STALE};
use std::{
    collections::VecDeque,
    fs,
    net::TcpListener,
    sync::{atomic::Ordering, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
const DEADLINE: Duration = Duration::from_secs(5);

struct Fixture {
    path: std::path::PathBuf,
    rig: rig::Rig,
    watch: Arc<spy::Watch>,
    server: layerfs_nfs::Server,
    writer: Client,
    root: Vec<u8>,
    handle: Vec<u8>,
}

impl Fixture {
    fn new(case: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "layerfs-nfs-read-claim-{}-{case}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&path));
        let source = path.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("file"), b"abc").unwrap();
        let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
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
        let mut writer = Client::connect(server.local_addr(), UID, GID);
        writer.wire = Some(watch.wire.clone());
        let root = writer.mnt("/");
        let (handle, _) = writer.lookup(&root, b"file").unwrap();
        Self {
            path,
            rig,
            watch,
            server,
            writer,
            root,
            handle,
        }
    }
    fn finish(self) {
        drop(self.writer);
        let (_, held) = self.rig.stop(self.server.stop());
        assert_eq!(held, 0);
        fs::remove_dir_all(self.path).unwrap();
    }
}

#[test]
fn commit_drain_retires_a_descriptor_then_waits_for_its_read_visit() {
    let mut fixture = Fixture::new("drain");
    assert_eq!(
        fixture.writer.write(&fixture.handle, 0, b"Abc").unwrap().0,
        3
    );
    assert_eq!(fixture.server.held().files, 1);

    let Fixture {
        watch,
        server,
        handle,
        ..
    } = &mut fixture;
    let address = server.local_addr();
    let (entered, selected) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *watch.pause_read.lock().unwrap() = Some(spy::PauseRead { entered, proceed });
    let reader = thread::spawn({
        let handle = handle.to_vec();
        move || Client::connect(address, UID, GID).read(&handle, 0, 3)
    });
    let descriptor = selected
        .recv_timeout(DEADLINE)
        .unwrap()
        .expect("READ of a written file borrows its open descriptor");
    let answer = thread::scope(|scope| {
        let drain = scope.spawn(|| server.close_files());
        let until = Instant::now() + DEADLINE;
        while server.held().files != 0 && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            server.held().files,
            0,
            "retire stopped offering the descriptor"
        );
        assert!(
            !watch.file_closes.lock().unwrap().contains(&descriptor),
            "Commit closed the descriptor while READ was paused"
        );
        resume.send(()).unwrap();
        let answer = reader.join().unwrap().unwrap();
        assert_eq!(drain.join().unwrap().unwrap(), 1);
        answer
    });
    assert_eq!(answer, (b"Abc".to_vec(), true));
    assert_eq!(
        watch
            .file_closes
            .lock()
            .unwrap()
            .iter()
            .filter(|id| **id == descriptor)
            .count(),
        1,
        "the descriptor was closed once after the read visit"
    );

    fixture.finish();
}

#[test]
fn commit_drain_skips_a_file_becoming_silly_named() {
    let mut fixture = Fixture::new("silly");
    let name = b".nfs000000000000000000000001";
    let (entered, selected) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *fixture.watch.pause_mutation.lock().unwrap() = Some(spy::PauseMutation { entered, proceed });
    let address = fixture.server.local_addr();
    let root = fixture.root.clone();
    let mover = thread::spawn(move || {
        Client::connect(address, UID, GID).rename(&root, b"file", &root, name)
    });
    selected.recv_timeout(DEADLINE).unwrap();
    thread::scope(|scope| {
        let (done, drained) = mpsc::channel();
        let server = &fixture.server;
        let drain = scope.spawn(move || done.send(server.close_files()).unwrap());
        let outcome = drained.recv_timeout(Duration::from_secs(2));
        resume.send(()).unwrap();
        mover.join().unwrap().unwrap();
        drain.join().unwrap();
        assert_eq!(outcome.unwrap().unwrap(), 0);
    });
    let (handle, _) = fixture.writer.lookup(&fixture.root, name).unwrap();
    assert_eq!(handle, fixture.handle);
    assert_eq!(
        fixture.writer.read(&handle, 0, 3).unwrap(),
        (b"abc".to_vec(), true)
    );
    fixture.finish();
}

#[test]
fn commit_drain_reports_an_uncertain_close_without_attempting_it_again() {
    let mut fixture = Fixture::new("uncertain");
    assert_eq!(
        fixture.writer.write(&fixture.handle, 0, b"abc").unwrap().0,
        3
    );
    fixture
        .watch
        .obscure_file_close
        .store(true, Ordering::Relaxed);
    let first = fixture.server.close_files().unwrap_err();
    let second = fixture.server.close_files().unwrap_err();
    assert_eq!(first.to_string(), second.to_string());
    assert!(first.to_string().contains("injected uncertain close"));
    assert_eq!(fixture.watch.file_closes.lock().unwrap().len(), 1);
    fixture.finish();
}

#[test]
fn stateless_read_avoids_implicit_open_and_eviction_jobs() {
    const COUNT: usize = layerfs_nfs::kernel::FILES_HELD + 76;
    let path =
        std::env::temp_dir().join(format!("layerfs-nfs-stateless-read-{}", std::process::id()));
    drop(fs::remove_dir_all(&path));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    for i in 0..COUNT {
        fs::write(source.join(format!("f{i:04}")), format!("payload-{i:04}")).unwrap();
    }
    let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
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
        true,
    );
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let handles: Vec<(usize, Vec<u8>)> = (0..COUNT)
        .map(|i| {
            let (handle, _) = client.lookup(&root, format!("f{i:04}").as_bytes()).unwrap();
            (i, handle)
        })
        .collect();

    let visits_before = watch.visits.load(Ordering::Acquire);
    let reads_before = watch.reads.lock().unwrap().len();
    let closes_before = watch.file_closes.lock().unwrap().len();
    for (i, handle) in &handles {
        let (bytes, eof) = client.read(handle, 0, 64).unwrap();
        assert!(eof);
        assert_eq!(bytes, format!("payload-{i:04}").into_bytes());
    }
    assert_eq!(
        watch.visits.load(Ordering::Acquire) - visits_before,
        0,
        "stateless READ must issue 0 Open observe_visit owner jobs"
    );
    assert_eq!(
        watch.file_closes.lock().unwrap().len() - closes_before,
        0,
        "stateless READ past FILES_HELD must trigger 0 LRU close_file jobs"
    );
    assert_eq!(
        watch.reads.lock().unwrap().len() - reads_before,
        COUNT,
        "exactly 1 read_visit owner job per file"
    );
    assert_eq!(server.held().files, 0);
    assert_eq!(server.close_files().unwrap(), 0);

    drop(client);
    let released = server.stop();
    assert_eq!(released.files, 0);
    let (_, held) = rig.stop(released);
    assert_eq!(held, 0);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn concurrent_read_and_remove_preserve_lookup_and_stale_semantics() {
    let mut fixture = Fixture::new("remove-race");
    let address = fixture.server.local_addr();
    let (entered, paused) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *fixture.watch.pause_read.lock().unwrap() = Some(spy::PauseRead { entered, proceed });

    let reader = thread::spawn({
        let handle = fixture.handle.clone();
        move || Client::connect(address, UID, GID).read(&handle, 0, 3)
    });
    let used_handle = paused.recv_timeout(DEADLINE).unwrap();
    assert_eq!(
        used_handle, None,
        "unopened file READ uses Held::Lookup rather than an implicit OpenFile"
    );

    // Unlink while the read request is paused before entering the owner:
    // REMOVE retires the lookup reference in the overlay, so the read visit
    // sees Stale rather than Io or fabricating an orphan.
    fixture.writer.remove(&fixture.root, b"file").unwrap();
    resume.send(()).unwrap();
    assert_eq!(
        reader.join().unwrap(),
        Err(STALE),
        "READ whose visit runs after REMOVE must return NFS3ERR_STALE"
    );
    assert_eq!(
        fixture.writer.read(&fixture.handle, 0, 3),
        Err(STALE),
        "subsequent READ after REMOVE must return NFS3ERR_STALE"
    );
    let resources = fixture
        .rig
        .bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap();
    assert_eq!(resources.open.orphan_files, 0);

    // Concurrent multi-file READ + REMOVE: every read returns either the bytes
    // or NFS3ERR_STALE, never EIO or another error, and leaves 0 descriptors/orphans.
    let mut targets = Vec::new();
    for i in 0..32 {
        let name = format!("race-{i}");
        let made = fixture
            .writer
            .touch(&fixture.root, name.as_bytes(), 0o644)
            .unwrap();
        fixture
            .writer
            .write(&made.handle, 0, b"race-bytes")
            .unwrap();
        targets.push((name, made.handle));
    }
    assert_eq!(fixture.server.close_files().unwrap(), 32);
    assert_eq!(fixture.server.held().files, 0);

    thread::scope(|scope| {
        let remover = scope.spawn(|| {
            let mut client = Client::connect(address, UID, GID);
            for (name, _) in &targets {
                client.remove(&fixture.root, name.as_bytes()).unwrap();
            }
        });
        for (_, handle) in &targets {
            let res = fixture.writer.read(handle, 0, 64);
            assert!(
                res == Ok((b"race-bytes".to_vec(), true)) || res == Err(STALE),
                "unexpected READ outcome during concurrent REMOVE: {res:?}"
            );
        }
        remover.join().unwrap();
    });
    assert_eq!(fixture.server.held().files, 0);
    let resources = fixture
        .rig
        .bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap();
    assert_eq!(resources.open.orphan_files, 0);

    fixture.finish();
}

#[test]
fn descriptor_eviction_follows_lru_and_skips_pinned_silly_files() {
    let path = std::env::temp_dir().join(format!("layerfs-nfs-lru-evict-{}", std::process::id()));
    drop(fs::remove_dir_all(&path));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("pinned"), b"pinned-data").unwrap();
    let mut rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
    rig.lookups_held = 32; // cache_file limit = 16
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");

    // Pin one file at the oldest position via silly-rename.
    let (pinned, _) = client.lookup(&root, b"pinned").unwrap();
    client
        .rename(&root, b"pinned", &root, b".nfs000000000000000000000002")
        .unwrap();
    assert_eq!(server.held().files, 1);

    // Fill the remaining 15 slots with created files (limit = 16).
    let mut created = Vec::new();
    for i in 0..15 {
        let made = client
            .touch(&root, format!("w{i:02}").as_bytes(), 0o644)
            .unwrap();
        client.write(&made.handle, 0, b"x").unwrap();
        created.push(made.handle);
    }
    assert_eq!(server.held().files, 16);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 0);

    // Touch the oldest unpinned file (w00) via READ so w01 becomes LRU.
    assert_eq!(
        client.read(&created[0], 0, 1).unwrap(),
        (b"x".to_vec(), true)
    );

    // Creating w15 must evict w01 (not pinned, and not the recently read w00).
    let w15 = client.touch(&root, b"w15", 0o644).unwrap();
    client.write(&w15.handle, 0, b"x").unwrap();
    assert_eq!(server.held().files, 16);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 1);

    // Verify w01 was the victim: re-writing w01 opens a new descriptor and evicts w02.
    client.write(&created[1], 0, b"y").unwrap();
    assert_eq!(watch.file_closes.lock().unwrap().len(), 2);

    // Pinned silly-renamed file was never evicted and remains readable, and
    // close_files drains only the 15 unpinned descriptors.
    assert_eq!(
        client.read(&pinned, 0, 64).unwrap(),
        (b"pinned-data".to_vec(), true)
    );
    assert_eq!(server.close_files().unwrap(), 15);
    assert_eq!(server.held().files, 1);
    assert_eq!(
        client.read(&pinned, 0, 64).unwrap(),
        (b"pinned-data".to_vec(), true)
    );

    drop(client);
    let (_, held) = rig.stop(server.stop());
    assert_eq!(held, 0);
    fs::remove_dir_all(path).unwrap();
}

fn silly_name(id: u32) -> Vec<u8> {
    format!(".nfs{id:024x}").into_bytes()
}

fn orphan_files(rig: &rig::Rig) -> u64 {
    rig.bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap()
        .open
        .orphan_files
}

/// Wraps `spy::Spy` so a test can pause more than one concurrent
/// `mutate_visit` in deterministic order without modifying `tests/support/`.
struct QueuedMutations {
    inner: Arc<dyn layerfs_vfs::ports::mount::MountServices>,
    pauses: Arc<Mutex<VecDeque<spy::PauseMutation>>>,
}

impl layerfs_vfs::ports::mount::MountServices for QueuedMutations {
    fn request(
        &self,
        fence: &layerfs_vfs::ports::mount::Fence,
    ) -> Result<
        Arc<dyn layerfs_vfs::ports::mount::RequestServices>,
        layerfs_vfs::ports::mount::ServiceError,
    > {
        Ok(Arc::new(QueuedMutationRequest {
            inner: self.inner.request(fence)?,
            pauses: self.pauses.clone(),
        }))
    }
}

struct QueuedMutationRequest {
    inner: Arc<dyn layerfs_vfs::ports::mount::RequestServices>,
    pauses: Arc<Mutex<VecDeque<spy::PauseMutation>>>,
}

impl layerfs_vfs::ports::mount::RequestServices for QueuedMutationRequest {
    fn directory_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
        read: layerfs_overlay::KernelDirectoryRead,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelDirectoryWindow>>,
    > {
        self.inner.directory_visit(mount, serial, handle, read)
    }
    fn directory_attributes(
        &self,
        scope: layerfs_overlay::KernelDirectoryAttributeScope,
        candidates: Vec<layerfs_overlay::KernelDirectoryAttributeCandidate>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Vec<layerfs_overlay::KernelDirectoryAttribute>>,
    > {
        self.inner.directory_attributes(scope, candidates)
    }
    fn publish_cookies(
        &self,
        offer: layerfs_overlay::KernelCookieOffer,
        names: Vec<layerfs_vfs::NameBytes>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.publish_cookies(offer, names)
    }
    fn close_directory(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.close_directory(mount, serial, handle)
    }
    fn read_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelWindow>>,
    > {
        self.inner.read_visit(mount, serial, handle, offset, length)
    }
    fn close_file(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.close_file(mount, serial, handle)
    }
    fn provider_failure(
        &self,
    ) -> Result<
        Option<layerfs_vfs::ports::mount::ServiceError>,
        layerfs_vfs::ports::mount::ServiceError,
    > {
        self.inner.provider_failure()
    }
    fn failed_base_read(
        &self,
        step: layerfs_vfs::ports::mount::ServiceError,
    ) -> layerfs_vfs::ports::mount::ServiceError {
        self.inner.failed_base_read(step)
    }
    fn observe_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        operation: layerfs_vfs::KernelReadOperation,
        facts: Arc<layerfs_vfs::VisitFacts>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelReadOutcome>>,
    > {
        self.inner
            .observe_visit(mount, request, serial, handle, operation, facts)
    }
    fn base(&self) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::BaseView> {
        self.inner.base()
    }
    fn mutate_visit(
        &self,
        request: layerfs_vfs::KernelVisitRequest,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelMutationOutcome>>,
    > {
        let pause = self.pauses.lock().unwrap().pop_front();
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            pause.proceed.recv_timeout(DEADLINE).unwrap();
        }
        self.inner.mutate_visit(request)
    }
    fn recognize(
        &self,
        serial: u64,
        offset: u64,
        data: layerfs_vfs::WriteData,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::WriteData> {
        self.inner.recognize(serial, offset, data)
    }
    fn forget(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.forget(mount, serial, count, lookup_owner)
    }
    fn reserve_serial(
        &self,
    ) -> Result<Result<u64, layerfs_vfs::requests::Declined>, layerfs_vfs::ports::mount::ServiceError>
    {
        self.inner.reserve_serial()
    }
    fn reply_attempted(
        &self,
        publication: layerfs_overlay::Publication,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.reply_attempted(publication)
    }
}

#[test]
fn stateless_read_paused_before_owner_then_silly_renamed() {
    let mut fixture = Fixture::new("silly-read-race");
    let address = fixture.server.local_addr();
    let visits_before = fixture.watch.visits.load(Ordering::Acquire);
    let reads_before = fixture.watch.reads.lock().unwrap().len();
    let closes_before = fixture.watch.file_closes.lock().unwrap().len();
    let (entered, paused) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *fixture.watch.pause_read.lock().unwrap() = Some(spy::PauseRead { entered, proceed });

    let reader = thread::spawn({
        let handle = fixture.handle.clone();
        move || Client::connect(address, UID, GID).read(&handle, 0, 3)
    });
    let used_handle = paused.recv_timeout(DEADLINE).unwrap();
    assert_eq!(
        used_handle, None,
        "unopened file READ must use Held::Lookup without an implicit Open"
    );
    assert_eq!(
        fixture.watch.visits.load(Ordering::Acquire) - visits_before,
        0,
        "stateless READ must issue 0 Open observe_visit owner jobs"
    );
    assert_eq!(
        fixture.watch.file_closes.lock().unwrap().len() - closes_before,
        0,
        "stateless READ must trigger 0 eviction close_file jobs"
    );

    let silly = silly_name(3);
    fixture
        .writer
        .rename(&fixture.root, b"file", &fixture.root, &silly)
        .unwrap();
    let visits_after_rename = fixture.watch.visits.load(Ordering::Acquire);
    let closes_after_rename = fixture.watch.file_closes.lock().unwrap().len();

    resume.send(()).unwrap();
    let answer = reader.join().unwrap();
    assert_eq!(
        answer,
        Ok((b"abc".to_vec(), true)),
        "stateless READ paused before owner then silly-renamed must return original bytes, not NFS3ERR_IO"
    );
    assert_eq!(
        fixture.watch.visits.load(Ordering::Acquire) - visits_after_rename,
        0,
        "resumed stateless READ must issue 0 Open observe_visit owner jobs"
    );
    assert_eq!(
        fixture.watch.file_closes.lock().unwrap().len() - closes_after_rename,
        0,
        "resumed stateless READ must trigger 0 close_file jobs"
    );
    assert_eq!(
        fixture.watch.reads.lock().unwrap().len() - reads_before,
        1,
        "stateless READ must execute exactly 1 read_visit"
    );

    fixture.writer.remove(&fixture.root, &silly).unwrap();
    assert_eq!(fixture.server.held().files, 0);
    assert_eq!(orphan_files(&fixture.rig), 0);
    assert_eq!(fixture.writer.read(&fixture.handle, 0, 3), Err(STALE));
    fixture.finish();
}

#[test]
fn same_serial_multiple_silly_names_keep_descriptor_until_last_removed() {
    let mut fixture = Fixture::new("multi-silly");
    let silly1 = silly_name(0x11);
    let silly2 = silly_name(0x12);

    fixture
        .writer
        .link(&fixture.handle, &fixture.root, b"link_a")
        .unwrap();
    assert_eq!(fixture.server.held().files, 0);

    fixture
        .writer
        .rename(&fixture.root, b"file", &fixture.root, &silly1)
        .unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"link_a", &fixture.root, &silly2)
        .unwrap();

    assert_eq!(fixture.server.held().files, 1);
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(fixture.server.held().files, 1);

    let (h1, _) = fixture.writer.lookup(&fixture.root, &silly1).unwrap();
    let (h2, _) = fixture.writer.lookup(&fixture.root, &silly2).unwrap();
    assert_eq!(h1, fixture.handle);
    assert_eq!(h2, fixture.handle);
    assert_eq!(
        fixture.writer.read(&h1, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );
    assert_eq!(
        fixture.writer.read(&h2, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );

    // Removing the first silly name must keep the descriptor pinned and readable.
    fixture.writer.remove(&fixture.root, &silly1).unwrap();
    assert_eq!(fixture.server.held().files, 1);
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(fixture.server.held().files, 1);
    assert_eq!(fixture.writer.lookup(&fixture.root, &silly1), Err(NOENT));
    let (remaining, _) = fixture.writer.lookup(&fixture.root, &silly2).unwrap();
    assert_eq!(remaining, fixture.handle);
    assert_eq!(
        fixture.writer.read(&remaining, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );

    // Removing the last silly name releases descriptor, lookup, and orphan.
    fixture.writer.remove(&fixture.root, &silly2).unwrap();
    assert_eq!(fixture.server.held().files, 0);
    assert_eq!(orphan_files(&fixture.rig), 0);
    assert_eq!(fixture.writer.read(&fixture.handle, 0, 16), Err(STALE));

    fixture.finish();
}

#[test]
fn real_to_silly_overwrite_releases_unshared_old_and_keeps_shared_old() {
    let mut fixture = Fixture::new("real-to-silly-overwrite");
    let k1 = silly_name(0x21);
    let k2 = silly_name(0x22);
    let k3 = silly_name(0x23);

    // Subcase 1: overwriting a silly key whose old serial has no other silly name
    // must release the old serial and keep the new serial pinned and readable.
    fixture
        .writer
        .rename(&fixture.root, b"file", &fixture.root, &k1)
        .unwrap();
    let second = fixture
        .writer
        .touch(&fixture.root, b"second", 0o644)
        .unwrap();
    fixture.writer.write(&second.handle, 0, b"def").unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"second", &fixture.root, &k1)
        .unwrap();

    assert_eq!(fixture.server.held().files, 1);
    assert_eq!(orphan_files(&fixture.rig), 1);
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(fixture.writer.read(&fixture.handle, 0, 16), Err(STALE));
    let (looked, _) = fixture.writer.lookup(&fixture.root, &k1).unwrap();
    assert_eq!(looked, second.handle);
    assert_eq!(
        fixture.writer.read(&second.handle, 0, 16).unwrap(),
        (b"def".to_vec(), true)
    );

    // Subcase 2: overwriting one silly key of a serial that keeps another silly
    // name must leave that old serial pinned and readable.
    let shared = fixture
        .writer
        .touch(&fixture.root, b"shared", 0o644)
        .unwrap();
    fixture.writer.write(&shared.handle, 0, b"ghi").unwrap();
    fixture
        .writer
        .link(&shared.handle, &fixture.root, b"shared_link")
        .unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"shared", &fixture.root, &k2)
        .unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"shared_link", &fixture.root, &k3)
        .unwrap();

    let third = fixture
        .writer
        .touch(&fixture.root, b"third", 0o644)
        .unwrap();
    fixture.writer.write(&third.handle, 0, b"jkl").unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"third", &fixture.root, &k2)
        .unwrap();

    assert_eq!(fixture.server.held().files, 3);
    assert_eq!(orphan_files(&fixture.rig), 3);
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(
        fixture.writer.read(&shared.handle, 0, 16).unwrap(),
        (b"ghi".to_vec(), true)
    );
    assert_eq!(
        fixture.writer.read(&third.handle, 0, 16).unwrap(),
        (b"jkl".to_vec(), true)
    );
    assert_eq!(
        fixture.writer.lookup(&fixture.root, &k2).unwrap().0,
        third.handle
    );
    assert_eq!(
        fixture.writer.lookup(&fixture.root, &k3).unwrap().0,
        shared.handle
    );

    fixture.writer.remove(&fixture.root, &k1).unwrap();
    fixture.writer.remove(&fixture.root, &k2).unwrap();
    fixture.writer.remove(&fixture.root, &k3).unwrap();
    assert_eq!(fixture.server.held().files, 0);
    assert_eq!(orphan_files(&fixture.rig), 0);
    assert_eq!(fixture.writer.read(&second.handle, 0, 16), Err(STALE));
    assert_eq!(fixture.writer.read(&shared.handle, 0, 16), Err(STALE));
    assert_eq!(fixture.writer.read(&third.handle, 0, 16), Err(STALE));

    fixture.finish();
}

#[test]
fn silly_to_silly_overwrite_releases_overwritten_serial() {
    let mut fixture = Fixture::new("silly-to-silly-overwrite");
    let k1 = silly_name(0x31);
    let k2 = silly_name(0x32);
    let k3 = silly_name(0x33);
    let k4 = silly_name(0x34);

    // Subcase 1: silly -> silly overwriting an unshared silly key must release
    // the overwritten serial B (previous code leaked B without calling unlinked).
    fixture
        .writer
        .rename(&fixture.root, b"file", &fixture.root, &k1)
        .unwrap();
    let other = fixture
        .writer
        .touch(&fixture.root, b"other", 0o644)
        .unwrap();
    fixture.writer.write(&other.handle, 0, b"xyz").unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"other", &fixture.root, &k2)
        .unwrap();
    assert_eq!(fixture.server.held().files, 2);
    assert_eq!(orphan_files(&fixture.rig), 2);

    fixture
        .writer
        .rename(&fixture.root, &k1, &fixture.root, &k2)
        .unwrap();

    assert_eq!(fixture.writer.lookup(&fixture.root, &k1), Err(NOENT));
    assert_eq!(
        fixture.writer.lookup(&fixture.root, &k2).unwrap().0,
        fixture.handle
    );
    assert_eq!(
        fixture.writer.read(&other.handle, 0, 16),
        Err(STALE),
        "overwritten silly serial must be released and return STALE"
    );
    assert_eq!(
        fixture.server.held().files,
        1,
        "overwritten silly serial descriptor must not leak"
    );
    assert_eq!(
        orphan_files(&fixture.rig),
        1,
        "overwritten silly serial orphan must not leak"
    );
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(
        fixture.writer.read(&fixture.handle, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );

    // Subcase 2: silly -> silly overwriting one key of a shared serial keeps
    // that serial pinned via its remaining silly name.
    let shared = fixture
        .writer
        .touch(&fixture.root, b"shared", 0o644)
        .unwrap();
    fixture.writer.write(&shared.handle, 0, b"uvw").unwrap();
    fixture
        .writer
        .link(&shared.handle, &fixture.root, b"shared_link")
        .unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"shared", &fixture.root, &k3)
        .unwrap();
    fixture
        .writer
        .rename(&fixture.root, b"shared_link", &fixture.root, &k4)
        .unwrap();

    fixture
        .writer
        .rename(&fixture.root, &k2, &fixture.root, &k3)
        .unwrap();
    assert_eq!(fixture.server.held().files, 2);
    assert_eq!(orphan_files(&fixture.rig), 2);
    assert_eq!(fixture.server.close_files().unwrap(), 0);
    assert_eq!(
        fixture.writer.lookup(&fixture.root, &k3).unwrap().0,
        fixture.handle
    );
    assert_eq!(
        fixture.writer.lookup(&fixture.root, &k4).unwrap().0,
        shared.handle
    );
    assert_eq!(
        fixture.writer.read(&fixture.handle, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );
    assert_eq!(
        fixture.writer.read(&shared.handle, 0, 16).unwrap(),
        (b"uvw".to_vec(), true)
    );

    fixture.writer.remove(&fixture.root, &k3).unwrap();
    fixture.writer.remove(&fixture.root, &k4).unwrap();
    assert_eq!(fixture.server.held().files, 0);
    assert_eq!(orphan_files(&fixture.rig), 0);
    assert_eq!(fixture.writer.read(&fixture.handle, 0, 16), Err(STALE));
    assert_eq!(fixture.writer.read(&shared.handle, 0, 16), Err(STALE));

    fixture.finish();
}

#[test]
fn overlapping_pending_silly_and_error_drop_balance_descriptor_pin() {
    let path = std::env::temp_dir().join(format!(
        "layerfs-nfs-read-claim-{}-pending-silly",
        std::process::id()
    ));
    drop(fs::remove_dir_all(&path));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("file"), b"abc").unwrap();
    let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let pauses = Arc::new(Mutex::new(VecDeque::new()));
    let spy = Arc::new(spy::Spy {
        inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let services = Arc::new(QueuedMutations {
        inner: spy,
        pauses: pauses.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let mut writer = Client::connect(server.local_addr(), UID, GID);
    writer.wire = Some(watch.wire.clone());
    let root = writer.mnt("/");
    let address = server.local_addr();

    // Part A: two hard-linked names concurrently silly-renamed stack two
    // PendingSilly reservations on the same serial; draining skips it until
    // both finish and both silly names are removed.
    let (file_handle, _) = writer.lookup(&root, b"file").unwrap();
    writer.link(&file_handle, &root, b"link_a").unwrap();
    let s1 = silly_name(0x41);
    let s2 = silly_name(0x42);

    let (e1, p1) = mpsc::channel();
    let (r1, g1) = mpsc::channel();
    let (e2, p2) = mpsc::channel();
    let (r2, g2) = mpsc::channel();
    {
        let mut queue = pauses.lock().unwrap();
        queue.push_back(spy::PauseMutation {
            entered: e1,
            proceed: g1,
        });
        queue.push_back(spy::PauseMutation {
            entered: e2,
            proceed: g2,
        });
    }

    let mover1 = thread::spawn({
        let root = root.clone();
        let s1 = s1.clone();
        move || Client::connect(address, UID, GID).rename(&root, b"file", &root, &s1)
    });
    p1.recv_timeout(DEADLINE).unwrap();
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(
        writer.read(&file_handle, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );

    let mover2 = thread::spawn({
        let root = root.clone();
        let s2 = s2.clone();
        move || Client::connect(address, UID, GID).rename(&root, b"link_a", &root, &s2)
    });
    p2.recv_timeout(DEADLINE).unwrap();
    // Both R1 and R2 now hold PendingSilly on the same serial.
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);

    // Finish R2 first: R1's PendingSilly and R2's silly name both keep it pinned.
    r2.send(()).unwrap();
    mover2.join().unwrap().unwrap();
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(
        writer.read(&file_handle, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );

    // Finish R1: now both silly names pin the single descriptor.
    r1.send(()).unwrap();
    mover1.join().unwrap().unwrap();
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);
    writer.remove(&root, &s2).unwrap();
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(
        writer.read(&file_handle, 0, 16).unwrap(),
        (b"abc".to_vec(), true)
    );
    writer.remove(&root, &s1).unwrap();
    assert_eq!(server.held().files, 0);
    assert_eq!(orphan_files(&rig), 0);
    assert_eq!(writer.read(&file_handle, 0, 16), Err(STALE));

    // Part B1: when two PendingSilly reservations overlap and one fails in
    // mutate_visit (source removed concurrently), its drop must not release
    // the surviving PendingSilly pin.
    let other = writer.touch(&root, b"other", 0o644).unwrap();
    writer.write(&other.handle, 0, b"xyz").unwrap();
    writer.link(&other.handle, &root, b"other_link").unwrap();
    assert_eq!(server.close_files().unwrap(), 1);
    assert_eq!(server.held().files, 0);

    let (e3, p3) = mpsc::channel();
    let (r3, g3) = mpsc::channel();
    let (e4, p4) = mpsc::channel();
    let (r4, g4) = mpsc::channel();
    {
        let mut queue = pauses.lock().unwrap();
        queue.push_back(spy::PauseMutation {
            entered: e3,
            proceed: g3,
        });
        queue.push_back(spy::PauseMutation {
            entered: e4,
            proceed: g4,
        });
    }
    let s3 = silly_name(0x43);
    let s4 = silly_name(0x44);
    let mover3 = thread::spawn({
        let root = root.clone();
        let s3 = s3.clone();
        move || Client::connect(address, UID, GID).rename(&root, b"other", &root, &s3)
    });
    p3.recv_timeout(DEADLINE).unwrap();
    let mover4 = thread::spawn({
        let root = root.clone();
        let s4 = s4.clone();
        move || Client::connect(address, UID, GID).rename(&root, b"other_link", &root, &s4)
    });
    p4.recv_timeout(DEADLINE).unwrap();
    assert_eq!(server.held().files, 1);

    // Queue is now empty, so REMOVE runs immediately and invalidates mover3.
    writer.remove(&root, b"other").unwrap();
    r3.send(()).unwrap();
    assert_eq!(mover3.join().unwrap().unwrap_err(), NOENT);

    // mover4 still holds PendingSilly, so close_files must not evict it.
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(
        writer.read(&other.handle, 0, 16).unwrap(),
        (b"xyz".to_vec(), true)
    );

    r4.send(()).unwrap();
    mover4.join().unwrap().unwrap();
    writer.remove(&root, &s4).unwrap();
    assert_eq!(server.held().files, 0);
    assert_eq!(orphan_files(&rig), 0);

    // Part B2: a single PendingSilly whose mutate_visit fails (source renamed
    // away while inode remains live) must release its pin on Drop with no leak.
    let solo = writer.touch(&root, b"solo", 0o644).unwrap();
    writer.write(&solo.handle, 0, b"solo").unwrap();
    assert_eq!(server.close_files().unwrap(), 1);
    assert_eq!(server.held().files, 0);

    let (e5, p5) = mpsc::channel();
    let (r5, g5) = mpsc::channel();
    pauses.lock().unwrap().push_back(spy::PauseMutation {
        entered: e5,
        proceed: g5,
    });
    let s5 = silly_name(0x45);
    let mover5 = thread::spawn({
        let root = root.clone();
        move || Client::connect(address, UID, GID).rename(&root, b"solo", &root, &s5)
    });
    p5.recv_timeout(DEADLINE).unwrap();
    assert_eq!(server.held().files, 1);

    // Rename keeps the inode alive under a new name, so its descriptor stays cached.
    writer.rename(&root, b"solo", &root, b"solo_moved").unwrap();
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 0);

    r5.send(()).unwrap();
    assert_eq!(mover5.join().unwrap().unwrap_err(), NOENT);

    // PendingSilly::drop must restore evictability so close_files drains it.
    assert_eq!(server.held().files, 1);
    assert_eq!(server.close_files().unwrap(), 1);
    assert_eq!(server.held().files, 0);
    assert_eq!(orphan_files(&rig), 0);
    assert_eq!(
        writer.read(&solo.handle, 0, 16).unwrap(),
        (b"solo".to_vec(), true)
    );

    drop(writer);
    let (_, held) = rig.stop(server.stop());
    assert_eq!(held, 0);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn all_pinned_high_watermark_evicts_one_unpinned_per_insert() {
    let path =
        std::env::temp_dir().join(format!("layerfs-nfs-all-pinned-hwm-{}", std::process::id()));
    drop(fs::remove_dir_all(&path));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    let mut rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
    rig.lookups_held = 32; // cache_file limit = 16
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");

    // Pin 18 files (> limit 16): all stay pinned beyond FILES_HELD limit.
    let mut pinned = Vec::new();
    for i in 0..18u32 {
        let name = format!("p{i:02}");
        let body = format!("pin-{i:02}").into_bytes();
        let made = client.touch(&root, name.as_bytes(), 0o644).unwrap();
        client.write(&made.handle, 0, &body).unwrap();
        let silly = silly_name(0x100 + i);
        client
            .rename(&root, name.as_bytes(), &root, &silly)
            .unwrap();
        pinned.push((silly, made.handle, body));
    }
    assert_eq!(server.held().files, 18);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 0);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(server.held().files, 18);

    // First unpinned insert sees no evictable victim and grows table to 19.
    let u0 = client.touch(&root, b"u0", 0o644).unwrap();
    client.write(&u0.handle, 0, b"0").unwrap();
    assert_eq!(server.held().files, 19);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 0);

    // Subsequent unpinned inserts each evict exactly one unpinned descriptor.
    let u1 = client.touch(&root, b"u1", 0o644).unwrap();
    client.write(&u1.handle, 0, b"1").unwrap();
    assert_eq!(server.held().files, 19);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 1);

    let u2 = client.touch(&root, b"u2", 0o644).unwrap();
    client.write(&u2.handle, 0, b"2").unwrap();
    assert_eq!(server.held().files, 19);
    assert_eq!(watch.file_closes.lock().unwrap().len(), 2);

    // Every pinned file remains intact and readable; close_files drains only u2.
    for (_, handle, body) in &pinned {
        assert_eq!(client.read(handle, 0, 32).unwrap(), (body.clone(), true));
    }
    assert_eq!(server.close_files().unwrap(), 1);
    assert_eq!(server.held().files, 18);

    for (silly, handle, _) in &pinned {
        client.remove(&root, silly).unwrap();
        assert_eq!(client.read(handle, 0, 32), Err(STALE));
    }
    assert_eq!(server.held().files, 0);
    assert_eq!(server.close_files().unwrap(), 0);
    assert_eq!(orphan_files(&rig), 0);

    drop(client);
    let (_, held) = rig.stop(server.stop());
    assert_eq!(held, 0);
    fs::remove_dir_all(path).unwrap();
}
