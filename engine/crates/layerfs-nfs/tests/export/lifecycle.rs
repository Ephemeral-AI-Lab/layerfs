//! Stopping an export: its threads end within the drain wait under a flood
//! of connections, and a call still served keeps the kernel until it ends.
use crate::{client, client::NFS, rig, spy};
use client::Client;
use layerfs_daemon::Mounted;
use layerfs_nfs::protocol::{
    rpc::{write_record, Records},
    xdr::Writer,
};
use layerfs_nfs::{Released, Server, ShutdownError, Unjoined};
use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, mpsc, Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
/// More connections at once than a listener's backlog holds.
const FLOOD: usize = 256;
/// Connections the flood got served before the export is stopped.
const SERVED: usize = 64;

#[test]
fn accept_flood_during_try_shutdown_drains_within_deadline() {
    flood_stops_within("flood", None);
}

/// The wake of the accept loop costs a fixed slice of the drain budget, not
/// the budget itself: under a flood, whose full backlog can hold a loopback
/// connect for about a second, a short budget still drains every thread.
#[test]
fn accept_flood_during_try_shutdown_leaves_a_short_drain_wait_its_budget() {
    flood_stops_within("flood-short", Some(Duration::from_millis(300)));
}

/// An export stopped under a flood of connections drains within its
/// `drain_wait` (the default when `None`).
fn flood_stops_within(label: &str, drain_wait: Option<Duration>) {
    let base = temp(label);
    let tree = base.join("tree");
    source(&tree);
    let rig = match drain_wait {
        Some(drain_wait) => rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(60))
            .with_drain_wait(drain_wait),
        None => rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(60)),
    };
    let budget = drain_wait.unwrap_or(layerfs_nfs::DEFAULT_DRAIN_WAIT);
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let address = server.local_addr();
    let held = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
    let (served, accepted) = mpsc::channel();
    let connectors: Vec<JoinHandle<()>> = (0..FLOOD)
        .map(|_| {
            let held = Arc::clone(&held);
            let served = served.clone();
            std::thread::spawn(move || {
                let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2))
                else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let call = call_record(NFS, 3, 0, &[]);
                if write_record(&mut stream, call.as_bytes()).is_err() {
                    return;
                }
                // A call each: the export accepted and served it before the
                // connection went idle.
                if matches!(Records::new().read(&mut stream), Ok(Some(_))) {
                    held.lock().unwrap().push(stream);
                    let _ = served.send(());
                }
            })
        })
        .collect();
    let mut served_before_stop = 0;
    let settled = Instant::now() + Duration::from_secs(5);
    while served_before_stop < SERVED && Instant::now() < settled {
        if accepted.recv_timeout(Duration::from_millis(20)).is_ok() {
            served_before_stop += 1;
        }
    }
    assert_eq!(served_before_stop, SERVED, "the flood reached the export");

    // The rest of the flood is still arriving.
    let started = Instant::now();
    let released = server.try_shutdown();
    let waited = started.elapsed();
    for connector in connectors {
        drop(connector.join());
    }
    assert_eq!(released, Ok(Released::default()));
    assert!(waited < budget, "{waited:?}");
    assert_eq!((server.exited(), server.joined()), (true, true));
    assert_eq!(server.active(), 0);
    assert!(held.lock().unwrap().len() >= SERVED);
    drop(held);
    // Nothing listens on the export's port any more.
    assert!(TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_err());
    drop(server);
    let (_, outstanding) = rig.stop(Released::default());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// A drain wait too long for the clock overflows no deadline: the stop has
/// none, and ends once its threads did.
#[test]
fn try_shutdown_with_a_drain_wait_beyond_the_clock_stops_the_export() {
    let base = temp("drain-wait-beyond-clock");
    drop(fs::remove_dir_all(&base));
    let src = base.join("src");
    source(&src);
    let rig = rig::Rig::new(&src, &base.join("rig"), Duration::from_secs(30))
        .with_drain_wait(Duration::MAX);
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    assert_eq!(server.try_shutdown(), Ok(Released::default()));
    assert_eq!((server.exited(), server.joined()), (true, true));
    // Dropping an export that stopped needs no second stop.
    drop(server);
    let (_, outstanding) = rig.stop(Released::default());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// How long the paused export's stop waits for its call. The later stop
/// must answer well inside it.
const PAUSED_DRAIN_WAIT: Duration = Duration::from_millis(500);

/// An export whose stop timed out on one call, and what the test still owes it.
struct Paused {
    base: PathBuf,
    rig: rig::Rig,
    watch: Arc<spy::Watch>,
    server: Server,
    /// The engine's kernel entries before the export looked anything up.
    baseline: u64,
    /// The paused READ, on a connection of its own.
    reading: JoinHandle<()>,
    proceed: mpsc::Sender<()>,
}
/// A read-only export with one READ paused inside its engine read: the
/// export holds a lookup reference and an open file for that call.
fn paused_export(label: &str) -> Paused {
    let base = temp(label);
    drop(fs::remove_dir_all(&base));
    let source = base.join("src");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("file"),
        b"a file read through one paused call\n",
    )
    .unwrap();
    let rig = rig::Rig::new(&source, &base.join("rig"), Duration::from_secs(60))
        .with_drain_wait(PAUSED_DRAIN_WAIT);
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        true,
    );
    let address = server.local_addr();
    let baseline = engine_holds(&rig).0;
    let mut c = Client::connect(address, UID, GID);
    let root = c.mnt("/");
    let (file, _) = c.lookup(&root, b"file").unwrap();
    drop(c);
    let (entered, entered_signal) = mpsc::channel();
    let (proceed, proceed_signal) = mpsc::channel();
    *watch.pause_read.lock().unwrap() = Some(spy::PauseRead {
        entered,
        proceed: proceed_signal,
    });
    let reading = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        let mut arguments = Writer::new();
        arguments.opaque(&file).u64(0).u32(4096);
        let call = call_record(NFS, 3, 6, arguments.as_bytes());
        write_record(&mut stream, call.as_bytes()).unwrap();
        // Stopped while the call waits, the export never answers it.
        let _ = Records::new().read(&mut stream);
    });
    entered_signal.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_held(&rig, baseline);
    Paused {
        base,
        rig,
        watch,
        server,
        baseline,
        reading,
        proceed,
    }
}
/// The export's kernel entries and open file handles.
fn engine_holds(rig: &rig::Rig) -> (u64, u64) {
    let open = rig
        .bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap()
        .open;
    (open.kernel_entries, open.file_handles)
}
fn assert_held(rig: &rig::Rig, baseline: u64) {
    let (entries, handles) = engine_holds(rig);
    assert!(
        entries > baseline && handles > 0,
        "entries {entries}, handles {handles}, baseline {baseline}"
    );
}
fn engine_released(rig: &rig::Rig, baseline: u64) -> bool {
    engine_holds(rig) == (baseline, 0)
}
/// Stops the export while its call is paused: the call is reported, not
/// joined, and nothing of the kernel is given back.
fn stop_while_paused(rig: &rig::Rig, watch: &spy::Watch, server: &Server, baseline: u64) {
    let ShutdownError::Unjoined(unjoined) = server
        .try_shutdown()
        .expect_err("a call still served is not joined")
    else {
        panic!("expected Unjoined shutdown error");
    };
    assert_eq!(unjoined.active, 1);
    until("the accept loop left", || server.exited());
    // A later stop does not wait again: it answers at once, not one drain
    // wait later.
    let again = Instant::now();
    assert_eq!(
        server.try_shutdown(),
        Err(ShutdownError::Unjoined(Unjoined {
            threads: 1,
            active: 1
        }))
    );
    assert!(
        again.elapsed() < PAUSED_DRAIN_WAIT,
        "the later stop waited {:?} of the {:?} it must not wait",
        again.elapsed(),
        PAUSED_DRAIN_WAIT
    );
    assert!(!server.joined());
    assert!(watch.file_closes.lock().unwrap().is_empty());
    assert_held(rig, baseline);
}
/// Waits for `condition` to hold, for five seconds at most.
fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let settled = Instant::now() + Duration::from_secs(5);
    while !condition() && Instant::now() < settled {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(condition(), "{what}");
}
/// One CALL record with AUTH_UNIX credentials.
fn call_record(program: u32, version: u32, procedure: u32, arguments: &[u8]) -> Writer {
    let mut credential = Writer::new();
    credential.u32(0).opaque(b"test").u32(UID).u32(GID).u32(0);
    let mut call = Writer::new();
    call.u32(0x215)
        .u32(0)
        .u32(2)
        .u32(program)
        .u32(version)
        .u32(procedure);
    call.u32(1).opaque(credential.as_bytes());
    call.u32(0).u32(0);
    call.fixed(arguments);
    call
}

#[test]
fn unjoined_try_shutdown_defers_kernel_release_until_last_worker_exits() {
    let Paused {
        base,
        rig,
        watch,
        server,
        baseline,
        reading,
        proceed,
    } = paused_export("unjoined-drop");
    stop_while_paused(&rig, &watch, &server, baseline);
    // Dropped while the call still waits, the export does not wait for it.
    let dropped = Instant::now();
    drop(server);
    assert!(dropped.elapsed() < Duration::from_secs(1));
    assert_held(&rig, baseline);
    assert!(watch.file_closes.lock().unwrap().is_empty());
    // The last thread to leave gives the kernel back.
    proceed.send(()).unwrap();
    until("the last thread gave the kernel back", || {
        engine_released(&rig, baseline)
    });
    assert!(!watch.file_closes.lock().unwrap().is_empty());
    drop(reading.join());
    let (_, outstanding) = rig.stop(Released::default());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn unjoined_export_releases_on_a_later_stop_once_its_last_call_ends() {
    let Paused {
        base,
        rig,
        watch,
        server,
        baseline,
        reading,
        proceed,
    } = paused_export("unjoined-kept");
    stop_while_paused(&rig, &watch, &server, baseline);
    proceed.send(()).unwrap();
    let mut released = None;
    until("a later stop gives the kernel back", || {
        released = server.try_shutdown().ok();
        released.is_some()
    });
    let released = released.unwrap();
    assert!(server.joined() && server.exited());
    assert_eq!(server.active(), 0);
    assert_eq!(
        (released.files, released.lookups, released.panicked_calls),
        (1, 1, 0)
    );
    assert!(engine_released(&rig, baseline));
    assert!(!watch.file_closes.lock().unwrap().is_empty());
    drop(reading.join());
    drop(server);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn try_shutdown_reports_release_panic_and_keeps_held_resources() {
    let base = temp("release-panic");
    drop(fs::remove_dir_all(&base));
    let src = base.join("src");
    source(&src);
    let rig = rig::Rig::new(&src, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let baseline = engine_holds(&rig).0;
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    let (file, _) = c.lookup(&root, b"README.md").unwrap();
    assert!(c.read(&file, 0, 4096).is_ok());
    drop(c);
    assert_held(&rig, baseline);

    watch.panic_file_close.store(true, Ordering::Release);
    assert_eq!(server.try_shutdown(), Err(ShutdownError::ReleasePanicked));
    assert_eq!(server.try_shutdown(), Err(ShutdownError::ReleasePanicked));
    assert!(server.joined() && server.exited());
    assert_held(&rig, baseline);

    // Dropping after a panicked release must not abort or release again.
    drop(server);
    assert_held(&rig, baseline);
    let _ = rig.stop(Released::default());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn try_shutdown_with_zero_drain_wait_wakes_idle_accept_loop() {
    let base = temp("zero-drain-wake");
    drop(fs::remove_dir_all(&base));
    let src = base.join("src");
    source(&src);
    let rig = rig::Rig::new(&src, &base.join("rig"), Duration::from_secs(30))
        .with_drain_wait(Duration::ZERO);
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    // Even with zero drain wait, the accept loop is woken instead of wedging.
    let first = server.try_shutdown();
    assert!(
        matches!(
            first,
            Ok(_) | Err(ShutdownError::Unjoined(Unjoined { active: 0, .. }))
        ),
        "{first:?}"
    );
    until("accept loop exits after zero-wait stop", || server.exited());
    assert_eq!(server.try_shutdown(), Ok(Released::default()));
    assert!(server.joined() && server.exited());
    assert_eq!(server.active(), 0);
    drop(server);
    let (_, outstanding) = rig.stop(Released::default());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn try_shutdown_succeeds_while_diagnostic_arc_is_held() {
    let base = temp("arc-shared");
    drop(fs::remove_dir_all(&base));
    let src = base.join("src");
    source(&src);
    let rig = rig::Rig::new(&src, &base.join("rig"), Duration::from_secs(30));
    let server = Arc::new(rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID));
    let diagnostic = Arc::clone(&server);
    assert_eq!(server.try_shutdown(), Ok(Released::default()));
    assert!(diagnostic.joined() && diagnostic.exited());
    drop(diagnostic);
    drop(server);
    let (_, outstanding) = rig.stop(Released::default());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-l{}-{label}", std::process::id()))
}
fn source(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("README.md"), b"# fixture\nhello nfs\n").unwrap();
    fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
}
