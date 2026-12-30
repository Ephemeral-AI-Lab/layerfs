//! #63/#64/#65: connections and round trips of PostgreSQL session opens,
//! counted on the wire by a loopback proxy in front of the server: each
//! server-to-client flight after a client flight is one round trip the
//! client waited for (TCP handshakes are not counted). Needs
//! `LAYERFS_TEST_POSTGRES_URL` (a URL or libpq keyword string) with
//! `sslmode=disable`; NOT_RUN without it.
use layerfs_history::records::StackInitialization;
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, Page,
};
use layerfs_persistence::{PostgresCheck, PostgresHandles, PostgresSelection};
use layerfs_storage::{ReservationBlocks, StoragePolicy};
use layerfs_store_service::store::open::open_store_observed;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

#[path = "../../../layerfs-persistence/tests/support/pg/conninfo.rs"]
mod conninfo;

const BINDING: &[u8] = b"store-service-open-cost";
const CURSOR: [u8; 32] = [43; 32];

#[derive(Default)]
struct Wire {
    connections: AtomicU64,
    round_trips: AtomicU64,
    /// While set, a new connection is closed at once (no server reached).
    refuse: std::sync::atomic::AtomicBool,
    /// The server side of every proxied connection, for [`Wire::cut`].
    servers: std::sync::Mutex<Vec<TcpStream>>,
}
impl Wire {
    /// Ends every connection made so far, as a server restart would.
    fn cut(&self) {
        for server in self.servers.lock().unwrap().drain(..) {
            let _ = server.shutdown(std::net::Shutdown::Both);
        }
    }
    fn take(&self) -> (u64, u64) {
        (
            self.connections.swap(0, Ordering::SeqCst),
            self.round_trips.swap(0, Ordering::SeqCst),
        )
    }
}

/// A proxy to `upstream` on a loopback port; its port.
fn proxy(upstream: String, wire: Arc<Wire>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            if wire.refuse.load(Ordering::SeqCst) {
                let _ = client.shutdown(std::net::Shutdown::Both);
                continue;
            }
            let Ok(server) = TcpStream::connect(&upstream) else {
                return;
            };
            wire.connections.fetch_add(1, Ordering::SeqCst);
            wire.servers
                .lock()
                .unwrap()
                .push(server.try_clone().unwrap());
            // 1: the client spoke last, 2: the server did
            let last = Arc::new(AtomicU8::new(0));
            for (mut from, mut to, side) in [
                (
                    client.try_clone().unwrap(),
                    server.try_clone().unwrap(),
                    1u8,
                ),
                (server, client, 2u8),
            ] {
                let (wire, last) = (wire.clone(), last.clone());
                std::thread::spawn(move || {
                    let mut buffer = vec![0; 64 * 1024];
                    while let Ok(n) = from.read(&mut buffer) {
                        if n == 0 {
                            break;
                        }
                        if last.swap(side, Ordering::SeqCst) == 1 && side == 2 {
                            wire.round_trips.fetch_add(1, Ordering::SeqCst);
                        }
                        if to.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    port
}

/// The `host:port` that `url` names, in either connection-string form, so the
/// proxy forwards to the server the environment supplied instead of assuming
/// the URL shape.
fn upstream(url: &str) -> String {
    let config: postgres::Config = url.parse().expect("LAYERFS_TEST_POSTGRES_URL");
    let host = match config.get_hosts().first().expect("a host") {
        postgres::config::Host::Tcp(host) => host.clone(),
        #[cfg(unix)]
        other => panic!("the proxy needs a TCP host, not {other:?}"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    format!("{host}:{port}")
}

/// Waits until the proxy forwarded the last reply (bounded).
fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(30));
}

#[test]
fn postgresql_open_costs_on_the_wire() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let wire = Arc::new(Wire::default());
    let port = proxy(upstream(&url), wire.clone());
    // `with_host` rewrites the endpoint in place in whichever form the
    // environment supplied: a URL keeps its user information, path and query,
    // and the keyword form keeps every other keyword.
    let proxied = conninfo::with_host(&url, "127.0.0.1", port);
    let schema = format!("lfs63_cost_{}", std::process::id());
    let selection = PostgresSelection::new(&proxied, &schema);
    let stack = LayerStackId::from_authority([7; 16]);
    let id = |tag: u8| layerfs_content::ObjectId::for_bytes(&[tag]);
    let result = std::panic::catch_unwind(|| {
        let created = PostgresHandles::create(
            &selection,
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 2,
            },
        )
        .unwrap();
        created
            .history
            .initialize_layerstack(&StackInitialization {
                logical: 0,
                stack,
                name: HistoryName::new("demo").unwrap(),
                scope: id(1),
                profile: id(2),
                genesis_root: id(3),
            })
            .unwrap();
        // a Branch to mount (#64)
        let demo = created
            .history
            .layer_stack_named(&HistoryName::new("demo").unwrap())
            .unwrap()
            .unwrap();
        created
            .history
            .fork(&ForkRequest {
                stack: demo.id,
                branch: BranchId::from_authority([8; 16]),
                name: HistoryName::new("work").unwrap(),
                source: ForkSource::Layer(demo.head_layer),
            })
            .unwrap();
        drop(created);
        settle();
        wire.take();
        let mut rows = Vec::new();
        let mut row = |name: &str, wire: &Wire| {
            settle();
            let (c, r) = wire.take();
            eprintln!("COST {name}: connections {c}, round trips {r}");
            rows.push((name.to_owned(), c, r));
        };

        // one read-only session open, as a Workspace reader opened before
        let reader = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
        row("session open (read-only)", &wire);
        drop(reader);
        let writer = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
        row("session open (writable)", &wire);
        drop(writer);
        let light = selection.clone().with_check(PostgresCheck::Light);
        let reader = PostgresHandles::open_read_only(&light, BINDING, CURSOR).unwrap();
        row("session open (read-only, light check)", &wire);
        drop(reader);

        // #65: the host side of a PostgreSQL sandbox.create now: one
        // light-checked session reads the binding and finds the project
        let (binding, attached) = PostgresHandles::attach_read_only(&light, CURSOR).unwrap();
        assert_eq!(binding, BINDING);
        let project = attached
            .history
            .layer_stack_named(&HistoryName::new("demo").unwrap())
            .unwrap();
        assert!(project.is_some());
        row("host create (attach + project lookup)", &wire);
        drop(attached);

        // #64 option A: the caller's side of a mount of a Sandbox
        // before option B (and of a status still): one light-checked session
        // finds the project and the Branch (id and head) by name. Since
        // option B a mount's caller reads nothing; its daemon finds the
        // Branch with its snapshot in one statement (row below).
        let (_, attached) = PostgresHandles::attach_read_only(&light, CURSOR).unwrap();
        let project = attached
            .history
            .layer_stack_named(&HistoryName::new("demo").unwrap())
            .unwrap()
            .unwrap();
        let branch = attached
            .history
            .branch_named(project.id, &HistoryName::new("work").unwrap())
            .unwrap();
        assert!(branch.is_some());
        row(
            "host mount, option A (held session: project + Branch)",
            &wire,
        );
        drop(attached);

        // the same mount as it ran before #64: a Store service open (its
        // fully checked writer), then `branch.list` by name on its
        // control reader, opened at that first read
        let opened = open_store_observed(
            layerfs_persistence::StoreSelection::Postgres(selection.clone()),
            BINDING,
            CURSOR,
            4,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        // two reads, as the Store service's lookups make them
        let stack = opened
            .store
            .published(|h| h.layer_stack_named(&HistoryName::new("demo").unwrap()))
            .unwrap()
            .unwrap();
        let found = opened
            .store
            .published(|h| h.branch_named(stack.id, &HistoryName::new("work").unwrap()))
            .unwrap();
        assert!(found.is_some());
        row("host mount before #64 (Store open + Branch)", &wire);
        drop(opened);
        settle();
        wire.take();

        // the host side of a PostgreSQL sandbox.create, as it ran before
        // #65: the reach check's binding read, a Store open, the project list
        let binding = PostgresHandles::binding(&selection).unwrap();
        assert_eq!(binding, BINDING);
        let opened = open_store_observed(
            layerfs_persistence::StoreSelection::Postgres(selection.clone()),
            BINDING,
            CURSOR,
            4,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        let listed = opened
            .store
            .published(|h| {
                h.layer_stacks(&Page {
                    cursor: None,
                    limit: 64,
                })
            })
            .unwrap();
        assert_eq!(listed.records.len(), 1);
        row("host create (reach + Store open + list)", &wire);
        drop(opened);
        settle();
        wire.take();

        // a daemon's Store open (light, as a Sandbox daemon opens), then mounts
        let opened = open_store_observed(
            layerfs_persistence::StoreSelection::Postgres(light.clone()),
            BINDING,
            CURSOR,
            4,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        // the daemon prepares its writer's mount statements at open (#768)
        opened.prepare_mounts().unwrap();
        row("daemon Store open", &wire);
        let ws = |n: u8| layerfs_history::WorkspaceId::from_authority([n; 32]).unwrap();
        let read = |store: &std::sync::Arc<layerfs_store_service::store::Store>, n: u8| {
            let ports = store.ports_for(id(1), ws(n));
            ports.canonical_lengths(&[id(3)]).unwrap();
        };
        opened.store.mount_reader(ws(1)).unwrap();
        row("mount reader (first, no reader opened at mount)", &wire);
        read(&opened.store, 1);
        row("first demand (opens pooled reader)", &wire);
        opened.store.close_reader(ws(1)).unwrap();
        row("unmount (idle reader kept in pool)", &wire);
        opened.store.mount_reader(ws(2)).unwrap();
        row("mount reader (second, no reader opened)", &wire);
        read(&opened.store, 2);
        row("second demand (reuses pooled reader)", &wire);
        opened.store.close_reader(ws(2)).unwrap();
        settle();
        wire.take();
        let found = opened
            .store
            .published(|h| h.layer_stack_named(&HistoryName::new("demo").unwrap()))
            .unwrap();
        assert!(found.is_some());
        row("control lookup (project by name)", &wire);
        // #64 option B: what the daemon's named bind reads in place of the
        // caller's lookups, on a reader already open: the project, the
        // Branch and its snapshot in one statement
        let named = opened
            .store
            .published(|h| {
                h.branch_snapshot_named(
                    &HistoryName::new("demo").unwrap(),
                    &HistoryName::new("work").unwrap(),
                )
            })
            .unwrap();
        assert!(matches!(named, layerfs_history::NamedSnapshot::Found(_)));
        row("daemon named snapshot (open reader, cold)", &wire);
        let missing = opened
            .store
            .published(|h| {
                h.branch_snapshot_named(
                    &HistoryName::new("demo").unwrap(),
                    &HistoryName::new("ghost").unwrap(),
                )
            })
            .unwrap();
        assert_eq!(missing, layerfs_history::NamedSnapshot::NoBranch);
        let missing = opened
            .store
            .published(|h| {
                h.branch_snapshot_named(
                    &HistoryName::new("ghost").unwrap(),
                    &HistoryName::new("work").unwrap(),
                )
            })
            .unwrap();
        assert_eq!(missing, layerfs_history::NamedSnapshot::NoStack);
        row("daemon named snapshot misses (warm, two)", &wire);
        // #394: a pooled reader whose connection ended (the proxy cuts every
        // connection) fails checkout and is replaced on the next borrow.
        let reuse = opened.store.reuse_work();
        assert_eq!((reuse.readers_opened, reuse.readers_reused), (1, 1));
        wire.cut();
        settle();
        wire.take();
        opened.store.mount_reader(ws(3)).unwrap();
        read(&opened.store, 3);
        row("demand after the idle reader's connection ended", &wire);
        let reuse = opened.store.reuse_work();
        assert_eq!((reuse.readers_opened, reuse.readers_reused), (2, 1));
        drop(opened);
        settle();
        wire.take();

        // #64 eager reader: one idle reader opens after readiness; the first
        // demand borrows it from the pool.
        let opened = open_store_observed(
            layerfs_persistence::StoreSelection::Postgres(light.clone()),
            BINDING,
            CURSOR,
            4,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        let read = |store: &std::sync::Arc<layerfs_store_service::store::Store>, n: u8| {
            let ports = store.ports_for(id(1), ws(n));
            ports.canonical_lengths(&[id(3)]).unwrap();
        };
        // the daemon prepares its writer's mount statements at open (#768)
        opened.prepare_mounts().unwrap();
        row("daemon Store open (eager reader daemon)", &wire);
        assert!(matches!(opened.store.prefill_reader(), Some(Ok(()))));
        row("idle reader after readiness", &wire);
        assert!(opened.store.prefill_reader().is_none(), "opened once");
        opened.store.mount_reader(ws(4)).unwrap();
        row(
            "first mount after readiness (no reader open at mount)",
            &wire,
        );
        read(&opened.store, 4);
        row(
            "first demand after readiness (takes the idle reader)",
            &wire,
        );
        let reuse = opened.store.reuse_work();
        assert_eq!(
            (
                reuse.readers_opened,
                reuse.readers_reused,
                reuse.readers_prefilled,
                reuse.prefill_failures
            ),
            (0, 1, 1, 0)
        );
        // an idle reader that cannot open is one counted failure; the first
        // demand then opens a pool reader and nothing opens it again
        drop(opened);
        settle();
        wire.take();
        let opened = open_store_observed(
            layerfs_persistence::StoreSelection::Postgres(light.clone()),
            BINDING,
            CURSOR,
            4,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        wire.refuse.store(true, Ordering::SeqCst);
        assert!(matches!(opened.store.prefill_reader(), Some(Err(_))));
        wire.refuse.store(false, Ordering::SeqCst);
        assert!(opened.store.prefill_reader().is_none(), "never tried again");
        opened.store.mount_reader(ws(5)).unwrap();
        read(&opened.store, 5);
        row("demand after the refused prefill (opens fresh)", &wire);
        let reuse = opened.store.reuse_work();
        assert_eq!(
            (
                reuse.readers_opened,
                reuse.readers_prefilled,
                reuse.prefill_failures
            ),
            (1, 0, 1)
        );
        drop(opened);
        rows
    });
    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// #394: 64 mounted Workspaces share at most `POOL_CAP` pooled readers, so
/// PostgreSQL backends stay bounded by `4 + POOL_CAP` (writer + admission /
/// lane + control + pool), independent of Workspace count.
#[test]
fn postgresql_64_mounted_workspaces_stay_within_the_pool_cap() {
    use crate::adversary::{self, TestStore};
    use crate::fault_proxy;
    use layerfs_history::{GcIntentKind, GcScopeKind, WorkspaceId};
    use layerfs_store_service::{
        filesystem::change::mutation::Mutation,
        store::{BindRequest, POOL_CAP, POOL_MIN},
        Owner, OwnerConfig,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const WORKSPACES: usize = 64;
    const THREADS: usize = 16;
    let contents: Vec<(String, Vec<u8>)> = (0..WORKSPACES)
        .map(|n| {
            (
                format!("/pool-{n}.bin"),
                adversary::random_bytes(0x6400 + n as u64, 16 * 1024),
            )
        })
        .collect();
    let seed: Vec<(&str, &[u8])> = contents
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let Some(store) = TestStore::postgres("pool64", &seed) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let branch = store.fork("pool64");
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = fault_proxy::FaultProxy::start(&url);
    let selection = store.selection_via(&proxied);
    let opened = open_store_observed(
        selection,
        &store.binding,
        adversary::CURSOR,
        WORKSPACES,
        0,
        ReservationBlocks::default(),
    )
    .unwrap();
    opened.prepare_mounts().unwrap();
    let overlay_dir = store.dir.join("pool64-overlay");
    std::fs::create_dir_all(&overlay_dir).unwrap();
    let owner = Owner::start(
        &overlay_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig {
            namespaces: WORKSPACES,
        },
    )
    .unwrap();
    let mut bounds = Vec::with_capacity(WORKSPACES);
    for n in 0..WORKSPACES {
        let mut bytes = [0u8; 32];
        bytes[0] = n as u8 + 1;
        bytes[1] = 0x64;
        let workspace = WorkspaceId::from_authority(bytes).unwrap();
        bounds.push(
            opened
                .store
                .bind(owner.client(), BindRequest { branch, workspace })
                .unwrap()
                .workspace,
        );
    }
    let mount_intents = |store: &layerfs_store_service::store::Store| {
        store
            .history()
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap()
            .into_iter()
            .filter(|intent| intent.kind == GcIntentKind::Mount)
            .count()
    };
    assert_eq!(mount_intents(&opened.store), WORKSPACES);

    let live_backends = |admin: &mut postgres::Client, proxy: &fault_proxy::FaultProxy| {
        let pids: Vec<i32> = proxy.pids().into_iter().flatten().collect();
        if pids.is_empty() {
            return 0;
        }
        admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE pid = ANY($1)",
                &[&pids],
            )
            .unwrap()
            .get::<_, i64>(0)
    };
    let store_ref = &opened.store;
    let stop = AtomicBool::new(false);
    let peak_backends = AtomicUsize::new(0);
    let peak_readers = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let monitor = scope.spawn(|| {
            let mut admin = store.admin();
            while !stop.load(Ordering::Relaxed) {
                let live = live_backends(&mut admin, &proxy).max(0) as usize;
                peak_backends.fetch_max(live, Ordering::Relaxed);
                peak_readers.fetch_max(store_ref.read_work().readers, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            live_backends(&mut admin, &proxy)
        });
        let mut workers = Vec::with_capacity(THREADS);
        let bounds_ref = &bounds;
        let contents_ref = &contents;
        for t in 0..THREADS {
            workers.push(scope.spawn(move || {
                for n in (t..WORKSPACES).step_by(THREADS) {
                    let view = Mutation::new(&bounds_ref[n]).unwrap();
                    let path = &contents_ref[n].0;
                    let stat = view.optional(path).unwrap().unwrap();
                    let bytes = view
                        .read(stat.serial, 0, contents_ref[n].1.len() as u32)
                        .unwrap();
                    assert_eq!(bytes, contents_ref[n].1, "bytes of {path}");
                    view.finish().unwrap();
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let last_backends = monitor.join().unwrap();
        peak_backends.fetch_max(last_backends.max(0) as usize, Ordering::Relaxed);
    });

    let during = store_ref.read_work();
    assert_eq!(during.lent, 0, "{during:?}");
    assert_eq!(during.quarantined, 0, "{during:?}");
    let max_backends = peak_backends.load(Ordering::Relaxed);
    let max_readers = peak_readers.load(Ordering::Relaxed);
    assert!(
        max_backends <= 4 + POOL_CAP,
        "peak PostgreSQL backends {max_backends} exceeds 4 + POOL_CAP"
    );
    assert!(
        max_readers <= 1 + POOL_CAP,
        "peak Store readers {max_readers} exceeds 1 + POOL_CAP"
    );
    assert!(
        opened.store.reuse_work().readers_opened <= POOL_CAP as u64,
        "{:?}",
        opened.store.reuse_work()
    );
    for bound in bounds {
        bound.close().unwrap();
    }
    let after = opened.store.read_work();
    assert_eq!(after.lent, 0, "{after:?}");
    assert!(after.readers <= 1 + POOL_MIN, "{after:?}");
    assert_eq!(
        mount_intents(&opened.store),
        0,
        "all mount intents released"
    );
    drop(opened);
    owner.stop().unwrap();
}
