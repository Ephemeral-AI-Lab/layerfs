//! Windows loopback NFSv3 over a real PostgreSQL Store and Workspace owner.
//! The layerfs-service package owns the foreground process and system client tests.
//! No drive mapping, SQLite Store or Unix importer.
#![cfg(windows)]

#[path = "../../layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "windows_nfs/control.rs"]
mod control;
#[path = "windows_nfs/fixture.rs"]
#[allow(dead_code)] // Only the service process tests use the startup pipe.
mod fixture;

use client::Client;
use fixture::{seed, BINDING, CURSOR};
use layerfs_daemon::{
    bootstrap::open_store_observed,
    store::{BindRequest, BoundWorkspace, CommitOptions, Store},
    Mounted, Owner, OwnerClient, OwnerConfig, OwnerError,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_nfs::{ExportConfig, Server};
use layerfs_overlay::{KernelMount, ProfileConfig};
use layerfs_persistence::{PostgresSelection, StoreSelection};
use std::{
    fs,
    net::{SocketAddr, TcpListener, UdpSocket},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

struct View {
    bound: Arc<BoundWorkspace>,
    mount: KernelMount,
    server: Server,
    discovery: SocketAddr,
    wire: Client,
    root: Vec<u8>,
}

impl View {
    fn start(
        store: &Arc<Store>,
        client: &OwnerClient,
        branch: BranchId,
        tag: u8,
        letter: u8,
        read_only: bool,
    ) -> Self {
        let host = layerfs_protocol::daemon::WindowsNfsEndpoint::host(Some(letter)).unwrap();
        Self::start_at(store, client, branch, tag, host, read_only)
    }
    fn start_at(
        store: &Arc<Store>,
        client: &OwnerClient,
        branch: BranchId,
        tag: u8,
        host: std::net::Ipv4Addr,
        read_only: bool,
    ) -> Self {
        let workspace = WorkspaceId::from_authority([tag; 32]).unwrap();
        let bound = Arc::new(
            store
                .bind(client.clone(), BindRequest { branch, workspace })
                .unwrap()
                .workspace,
        );
        let operation = bound.operation().unwrap();
        let root = operation
            .workspace()
            .base()
            .unwrap()
            .root()
            .root_inode()
            .serial();
        operation
            .workspace()
            .prepare_serials(operation.ports())
            .unwrap();
        drop(operation);
        let mount = client.kernel_mount(bound.route(), root).unwrap();
        let mut nonce = [0; 16];
        layerfs_os::random::fill(&mut nonce).unwrap();
        let mut config =
            ExportConfig::writable(format!("/{:032x}", u128::from_ne_bytes(nonce)), 501, 20);
        config.read_only = read_only;
        // Portmapper needs one port on both transports.
        // A TCP ephemeral port does not imply UDP availability.
        let discovery = SocketAddr::from((host, 111));
        let mut server = Server::start(
            TcpListener::bind((host, 0)).unwrap(),
            Arc::new(Mounted(bound.clone())),
            mount,
            config,
        )
        .unwrap();
        assert_eq!(server.publish_port(discovery.port()).unwrap(), discovery);
        assert!(server.serving());
        let mut wire = Client::connect(server.local_addr(), 501, 20);
        let root = wire.mnt(server.path());
        Self {
            bound,
            mount,
            server,
            discovery,
            wire,
            root,
        }
    }
    fn publish(&self) {
        self.server.close_files().unwrap();
        let success = self
            .bound
            .commit_captured(&CommitOptions::default())
            .unwrap_or_else(|failure| panic!("Commit failed: {:?}", failure.error));
        let Some(CommitOutcome::Committed {
            record,
            displaced: None,
        }) = success.history
        else {
            panic!("expected an uncontested publication")
        };
        println!("LayerFS Commit {:?}", record.id);
        self.server.installed().unwrap();
    }
    fn stop(self, client: &OwnerClient, dir: &Path) {
        let Self {
            bound,
            mount,
            mut server,
            discovery,
            wire,
            ..
        } = self;
        drop(wire);
        server.stop_discovery().unwrap();
        {
            let _tcp = TcpListener::bind(discovery).expect("discovery TCP socket retained");
            let _udp = UdpSocket::bind(discovery).expect("discovery UDP socket retained");
        }
        assert_eq!(server.stop().retained, 0);
        let route = bound.route();
        let namespace = route.namespace();
        let id = bound.identity().to_bytes();
        client.kernel_revoke(route, mount).unwrap();
        bound.close().unwrap();
        drop(bound);
        client.retire_namespace(namespace).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match client.observe_cleanup(None, namespace, id) {
                Ok(layerfs_overlay::CleanupState::Queued) if Instant::now() < deadline => {
                    std::thread::yield_now()
                }
                Err(OwnerError::Retained(cause)) => {
                    assert!(
                        matches!(cause.as_ref(),OwnerError::Deletion{cause,..} if cause.kind()==std::io::ErrorKind::Unsupported),
                        "{cause:?}"
                    );
                    let retained = dir.join(format!("{namespace}.sqlite"));
                    assert!(retained.is_file());
                    println!("NOT_CLEANED {}", retained.display());
                    break;
                }
                other => panic!("unexpected overlay custody {other:?}"),
            }
        }
    }
}

fn start(selection: &PostgresSelection, dir: &Path) -> (Arc<Store>, Owner) {
    fs::create_dir(dir).unwrap();
    let opened = open_store_observed(
        StoreSelection::Postgres(selection.clone().with_mounts()),
        BINDING,
        CURSOR,
        4,
        32 * 1024 * 1024,
        Default::default(),
    )
    .unwrap();
    opened.prepare_mounts().unwrap();
    let store = opened.store;
    let owner = Owner::start(
        &dir.join("template.sqlite"),
        ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    (store, owner)
}

fn read_published(view: &mut View, data: &[u8]) {
    let root = &view.root;
    let wire = &mut view.wire;
    let (entries, _) = wire.list(root, 4096, true);
    assert_eq!(entries.iter().filter(|e| e.name == b"final").count(), 1);
    for name in [b"gone".as_slice(), b"before"] {
        assert_eq!(wire.lookup(root, name).unwrap_err(), 2);
    }
    let dir = wire.lookup(root, b"final").unwrap().0;
    assert_eq!(wire.lookup(&dir, b"deleted").unwrap_err(), 2);
    let file = wire.lookup(&dir, b"file.bin").unwrap().0;
    assert_eq!(wire.read_all(&file, 4096), data);
    let companion = wire.lookup(&dir, b"._item").unwrap().0;
    assert_eq!(wire.read_all(&companion, 128), b"ordinary");
}

#[test]
#[ignore = "needs private PostgreSQL and exclusive loopback TCP/UDP 111 on both discovery slots"]
fn writable_exports_publish_reopen_and_retain_overlays() {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").expect("private PostgreSQL database");
    let pid = std::process::id();
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-wire"));
    fs::create_dir(&home).unwrap();
    let selection = PostgresSelection::new(&url, format!("win_nfs_{pid}"));
    let branch = seed(&selection);
    let mut payload: Vec<u8> = (0..70003).map(|i| (i * 29 + 71) as u8).collect();
    let dir = home.join("first");
    {
        let (store, owner) = start(&selection, &dir);
        let client = owner.client();
        let mut writer = View::start(&store, &client, branch, 21, b'Z', false);
        let mut peer = View::start(&store, &client, branch, 22, b'Y', true);
        let root = &writer.root;
        let wire = &mut writer.wire;
        let folder = wire.mkdir(root, b"before", 0o755).unwrap().handle;
        wire.mkdir(root, b"gone", 0o755).unwrap();
        wire.rmdir(root, b"gone").unwrap();
        let file = wire.touch(&folder, b"file.bin", 0o644).unwrap().handle;
        wire.write_all(&file, 0, &payload, 16384);
        wire.write_all(&file, 4093, b"changed!", 8);
        payload[4093..4101].copy_from_slice(b"changed!");
        wire.commit(&file).unwrap();
        let ordinary = wire.touch(&folder, b"._item", 0o644).unwrap().handle;
        wire.write_all(&ordinary, 0, b"ordinary", 8);
        wire.touch(&folder, b"deleted", 0o644).unwrap();
        wire.remove(&folder, b"deleted").unwrap();
        wire.rename(root, b"before", root, b"final").unwrap();
        read_published(&mut writer, &payload);
        assert_eq!(peer.wire.lookup(&peer.root, b"final").unwrap_err(), 2);
        assert!(matches!(
            peer.wire.mkdir(&peer.root, b"forbidden", 0o755),
            Err(30)
        ));
        writer.publish();
        read_published(&mut writer, &payload);
        assert_eq!(peer.wire.lookup(&peer.root, b"final").unwrap_err(), 2);
        writer.stop(&client, &dir);
        assert!(peer.wire.getattr(&peer.root).is_ok());
        peer.stop(&client, &dir);
        assert_eq!(store.read_work().lent, 0);
        owner.stop().unwrap();
    }
    {
        let dir = home.join("reopened");
        let (store, owner) = start(&selection, &dir);
        let client = owner.client();
        let mut fresh = View::start(&store, &client, branch, 23, b'Z', true);
        read_published(&mut fresh, &payload);
        fresh.stop(&client, &dir);
        assert_eq!(store.read_work().lent, 0);
        owner.stop().unwrap();
    }
}

/// This observes late RPCs on one live export without further filesystem
/// activity. An observation of UMNT cannot stand in for a client flush.
#[test]
#[ignore = "private PostgreSQL, Windows Client for NFS, default anonymous IDs, loopback port 111"]
fn system_unc_idle_requests_after_last_read() {
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-idle"));
    fs::create_dir(&home).unwrap();
    let selection = PostgresSelection::new(&url, format!("win_idle_{pid}"));
    let branch = seed(&selection);
    let dir = home.join("first");
    let (store, owner) = start(&selection, &dir);
    let client = owner.client();
    let host = std::net::Ipv4Addr::new(127, 0, 104, 104);
    let mut view = View::start_at(&store, &client, branch, 102, host, false);
    let marker = view
        .wire
        .touch(&view.root, b"marker", 0o644)
        .unwrap()
        .handle;
    view.wire.write_all(&marker, 0, b"visible", 7);
    view.wire.commit(&marker).unwrap();
    view.publish();
    let path = format!(r"\\{host}\{}\marker", &view.server.path()[1..]);
    let count = |name| {
        view.server
            .counters()
            .into_iter()
            .find(|c| c.procedure == name)
            .map_or(0, |c| c.calls)
    };
    let mnt = count("MNT");
    let reads = count("READ");
    let start = Instant::now();
    println!("CHECK Windows read begins");
    assert_eq!(fs::read(path).unwrap(), b"visible");
    let closed = Instant::now();
    // The Windows access itself can probe and unmount before serving
    // the file. Only observe an additional UMNT after the read returns.
    let baseline = view.server.unmount_replies();
    println!("CHECK UMNT at close {baseline}");
    assert!(count("MNT") > mnt && count("READ") > reads);
    println!(
        "CHECK Windows file closed at {} ms",
        start.elapsed().as_millis()
    );
    let mut prior = Vec::new();
    let mut umnt = false;
    let deadline = (start + Duration::from_secs(65)).min(closed + Duration::from_secs(55));
    loop {
        let snapshot: Vec<_> = view
            .server
            .counters()
            .into_iter()
            .map(|c| (c.procedure, c.calls))
            .collect();
        if prior != snapshot {
            println!(
                "CHECK observed {} ms {:?}",
                closed.elapsed().as_millis(),
                snapshot
            );
            prior = snapshot;
        }
        if view.server.unmount_replies() > baseline {
            umnt = true;
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
    let observed = closed.elapsed();
    println!("CHECK idle UMNT {umnt} after {} ms", observed.as_millis());
    assert!(view.server.serving());
    view.stop(&client, &dir);
    assert_eq!(store.read_work().lent, 0);
    owner.stop().unwrap();
    assert!(
        umnt || observed >= Duration::from_secs(45),
        "idle window incomplete"
    );
}
