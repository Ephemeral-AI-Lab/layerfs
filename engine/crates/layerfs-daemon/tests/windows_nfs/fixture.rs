//! Shared Windows test Store, private startup pipe and authenticated connection.
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::{
    build_filesystem, profile_id, scope_for_seed, DirectoryUpdate, FilesystemInput,
    FilesystemObjects, FilesystemResources, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{ContentResult, FinalizedConsumer, FinalizedObject, ObjectId};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, ReserveRequest, StackInitialization,
};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_protocol::{
    duplex::{self, Connection},
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    DaemonStore, KernelRoute, StoreAuthority,
};
use layerfs_storage::{Storage, StoragePolicy};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(8);
pub(super) const HANDSHAKE_MS: u32 = 4000;
pub(super) const CONTROL_SLOTS: u16 = 4;
pub(super) const BINDING: &[u8] = b"layerfs-windows-nfs-integration";
pub(super) const CURSOR: [u8; 32] = [64; 32];

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

// Seed one empty directory directly for service-only tests.
pub(super) fn seed(selection: &PostgresSelection) -> BranchId {
    seed_named(selection, "main")
}

// The public named mount selects a task Branch, never the project's main line.
pub(super) fn seed_named(selection: &PostgresSelection, name: &str) -> BranchId {
    let handles = PostgresHandles::create(
        selection,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    seed_stack(
        storage,
        &handles.history,
        name,
        LayerStackId::from_authority([12; 16]),
    )
    .0
}

pub(super) fn seed_stack(
    storage: Storage,
    history: &dyn HistoryCatalog,
    name: &str,
    stack: LayerStackId,
) -> (BranchId, LayerStackId, ObjectId) {
    let scope = scope_for_seed([11; 32]);
    let serial = history
        .reserve_inodes(&ReserveRequest {
            scope: scope.object(),
            count: 1,
        })
        .unwrap()
        .start;
    let inode = InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 0,
        content_root: ObjectId::for_bytes(b"root"),
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o755,
            mtime_seconds: 1_700_000_000,
            mtime_nanoseconds: 0,
        }),
    };
    let input = FilesystemInput {
        base: None,
        scope,
        root_serial: serial,
        directories: &[DirectoryUpdate {
            parent: serial,
            changes: Vec::new(),
        }],
        inodes: &[InodeUpdate {
            serial,
            value: inode,
        }],
        new_inodes: &[serial],
        resources: FilesystemResources::default(),
    };
    let mut emitted = Emitted::default();
    let reader = storage.reader().unwrap();
    let root = {
        let mut objects = FilesystemObjects::new(&reader, &mut emitted);
        build_filesystem(&mut objects, &input, None).unwrap().root.0
    };
    drop(reader);
    let save = storage.begin_save().unwrap();
    for object in emitted.0 {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
    let stack = history
        .initialize_layerstack(&StackInitialization {
            stack,
            name: HistoryName::new("windows").unwrap(),
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: root,
            logical: 0,
        })
        .unwrap();
    let branch = BranchId::from_authority([13; 16]);
    history
        .fork(&ForkRequest {
            stack: stack.id,
            branch,
            name: HistoryName::new(name).unwrap(),
            source: ForkSource::Layer(stack.head_layer),
        })
        .unwrap();
    (branch, stack.id, root)
}

pub(super) struct Process(pub(super) Child);

/// Validate both Cargo's local target and a transferred test executable.
pub(super) fn check_service(exe: &Path) {
    assert!(
        exe.is_absolute()
            && exe
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("layerfs-service.exe"))
            && exe.is_file(),
        "expected an absolute path to layerfs-service.exe"
    );
}

impl Process {
    pub(super) fn start(exe: &Path) -> Self {
        check_service(exe);
        Self(
            Command::new(exe)
                .arg("--windows-nfs-stdin")
                .env_remove("LAYERFS_TEST_POSTGRES_URL")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        )
    }

    pub(super) fn input(&mut self, bytes: &[u8]) {
        self.0.stdin.take().unwrap().write_all(bytes).unwrap();
    }

    pub(super) fn terminate(&mut self) {
        assert!(self.0.try_wait().unwrap().is_none());
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success());
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) && self.0.kill().is_ok() {
            let _ = self.0.wait();
        }
    }
}

pub(super) fn postgres(url: &str, schema: &str) -> DaemonStore {
    DaemonStore::Postgres {
        url: url.to_owned(),
        schema: schema.to_owned(),
        synchronous_commit: "off".into(),
        authority: StoreAuthority {
            binding: BINDING.to_vec(),
            cursor_key: CURSOR,
        },
    }
}

pub(super) fn setup_store(
    store: DaemonStore,
    dir: &Path,
) -> (DaemonSetup, duplex::Keypair, [u8; 32]) {
    let server = duplex::generate_keypair().unwrap();
    let client = duplex::generate_keypair().unwrap();
    let value = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: server.private,
        control_peer: client.public,
        route: KernelRoute::Nfs,
        overlay: dir.join("template.sqlite").to_str().unwrap().into(),
        mounts: dir.with_file_name("unused-mounts").to_str().unwrap().into(),
        command_uid: 501,
        command_gid: 20,
        limits: DaemonLimits {
            connections: CONTROL_SLOTS,
            handshake_ms: HANDSHAKE_MS,
            idle_ttl_ms: 16000,
            request_deadline_ms: 20000,
            cache_bytes: 16 * 1024 * 1024,
            namespaces: 8,
            pager_kib: 512,
            serial_low_water: 0,
        },
        store,
        idle_exit: None,
    };
    (value, client, server.public)
}

pub(super) fn launch(exe: &Path, url: &str, schema: &str, dir: &Path) -> (Process, Connection) {
    launch_for(exe, url, schema, dir, (501, 20))
}
pub(super) fn launch_for(
    exe: &Path,
    url: &str,
    schema: &str,
    dir: &Path,
    (uid, gid): (u32, u32),
) -> (Process, Connection) {
    let (process, [connection]) = launch_connections(exe, url, schema, dir, (uid, gid));
    (process, connection)
}

pub(super) fn launch_connections<const N: usize>(
    exe: &Path,
    url: &str,
    schema: &str,
    dir: &Path,
    (uid, gid): (u32, u32),
) -> (Process, [Connection; N]) {
    launch_store(exe, postgres(url, schema), dir, (uid, gid))
}

pub(super) fn launch_store<const N: usize>(
    exe: &Path,
    store: DaemonStore,
    dir: &Path,
    (uid, gid): (u32, u32),
) -> (Process, [Connection; N]) {
    let (process, connect) = control_listener(exe, store, dir, (uid, gid), N > 1);
    (process, std::array::from_fn(|_| connect()))
}

/// Keep the credentials in the dialer for tests that need a fresh
/// authenticated connection after the preceding one has closed.
pub(super) fn control_listener(
    exe: &Path,
    store: DaemonStore,
    dir: &Path,
    (uid, gid): (u32, u32),
    interrupt_first_handshake: bool,
) -> (Process, impl Fn() -> Connection) {
    fs::create_dir(dir).unwrap();
    let (mut config, client, public) = setup_store(store, dir);
    (config.command_uid, config.command_gid) = (uid, gid);
    let mut process = Process::start(exe);
    let stdout = process.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut line = String::new();
        let mut reader = BufReader::new(stdout);
        if reader.read_line(&mut line).is_ok() {
            let _ = sender.send(line);
        }
    });
    process.input(&config.encode().unwrap());
    let line = receiver.recv_timeout(WAIT).expect("startup reply");
    let address: SocketAddr = line
        .trim_end()
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .expect("authenticated listener address")
        .parse()
        .unwrap();
    assert_eq!(address.ip(), std::net::Ipv4Addr::LOCALHOST);
    assert_ne!(address.port(), 0);
    assert!(!Path::new(&config.mounts).exists());
    if interrupt_first_handshake {
        // One client disconnects before completing a handshake. The
        // listener must still accept both real control connections.
        let mut early = TcpStream::connect_timeout(&address, WAIT).unwrap();
        early.set_write_timeout(Some(WAIT)).unwrap();
        early.write_all(&[0]).unwrap();
    }
    let connect = move || {
        let stream = TcpStream::connect_timeout(&address, WAIT).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        duplex::initiate(stream, &client.private, public).unwrap()
    };
    (process, connect)
}

pub(super) fn getport(address: std::net::Ipv4Addr, program: u32, tcp: bool) -> u16 {
    use layerfs_nfs::protocol::{
        rpc::{write_record, Records},
        xdr::{Reader, Writer},
    };
    let mut data = Writer::new();
    for n in [333, 0, 2, 100_000, 2, 3, 0, 0, 0, 0, program, 3, 6, 0] {
        data.u32(n);
    }
    let addr = (address, 111).into();
    let bytes = if tcp {
        let mut stream = TcpStream::connect_timeout(&addr, WAIT).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        write_record(&mut stream, data.as_bytes()).unwrap();
        Records::new().read(&mut stream).unwrap().unwrap()
    } else {
        let socket = std::net::UdpSocket::bind((address, 0)).unwrap();
        socket.connect(addr).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        socket.set_write_timeout(Some(WAIT)).unwrap();
        socket.send(data.as_bytes()).unwrap();
        let mut buf = [0; 512];
        let n = socket.recv(&mut buf).unwrap();
        buf[..n].to_vec()
    };
    let mut input = Reader::new(&bytes);
    for expected in [333, 1, 0, 0, 0, 0] {
        assert_eq!(input.u32().unwrap(), expected);
    }
    let port = u16::try_from(input.u32().unwrap()).unwrap();
    assert_eq!(input.remaining(), 0);
    assert_ne!(port, 0);
    port
}

/// Only for isolated Windows Client for NFS tests. A path probe can send an
/// early UMNT. After verifying data, hold a real read handle to a known
/// file across the first sample. A reply that races the last close has
/// an unknown order. Record the gap and require a new increment over the
/// post-close sample. This proves neither a flush nor which client sent it.
pub(super) fn wait_for_late_umnt(
    caller: &str,
    witness: &std::path::Path,
    mut observe: impl FnMut() -> u64,
) {
    let last = std::fs::File::open(witness).expect("open verified file for idle observation");
    let held = observe();
    let start = std::time::Instant::now();
    drop(last);
    let before = observe();
    assert!(
        before >= held,
        "Windows UMNT counter went backwards during close"
    );
    if before != held {
        println!("CHECK {caller} UMNT across close {held} -> {before}, ordering unknown");
    }
    let limit = Duration::from_secs(23);
    loop {
        assert!(
            start.elapsed() < limit,
            "no timely Windows UMNT for {caller}"
        );
        let now = observe();
        let elapsed = start.elapsed();
        assert!(elapsed < limit, "no timely Windows UMNT for {caller}");
        if now > before {
            println!(
                "CHECK {caller} UMNT {before} -> {now} after {} ms",
                elapsed.as_millis()
            );
            return;
        }
        assert_eq!(now, before, "Windows UMNT counter went backwards");
        std::thread::sleep(Duration::from_millis(250).min(limit - elapsed));
    }
}
