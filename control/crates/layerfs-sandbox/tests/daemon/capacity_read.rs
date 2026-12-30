//! The `backend.daemon.connection_failures` read model's bounds (#540,
//! #543): one query ends its control session instead of dropping the socket,
//! a daemon that trickles is fenced at the deadline, a read on the Sandbox's
//! pool takes no second connection, and a connection a fence or a session end
//! quarantined is never lent again or reported as an attempt.
//!
//! Nothing runs: a stand-in daemon answers the query on the connections it
//! accepts, and counts what it saw.
use crate::thread_limit;
use layerfs_home::disk::paths;
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    Answer, Call, CapacityModel, DaemonPhase, DaemonStatus, Reply, Request, OPERATION,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::SandboxRecord;
use layerfs_sandbox::route::daemon::channel::exchange::ControlPhase;
use layerfs_sandbox::route::daemon::channel::operator;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call as HostCall, Host, Message};
use layerfs_sandbox::status::capacity;
use layerfs_sandbox::{OperationCause, SdkError};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

/// Names the homes of one test process apart.
static HOMES: AtomicUsize = AtomicUsize::new(0);

/// Held by each test that adds to the process's live Sandbox table
/// (`registry::SANDBOXES`), so one test's live entry and its idle pooled
/// connection are never counted by another's `end_idle_sessions`.
static REGISTRY: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn tempdir(tag: &str) -> PathBuf {
    let sequence = HOMES.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("lfs-capr-{tag}-{}-{sequence}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A model of a full daemon at limit 32.
fn model() -> SdkValue {
    CapacityModel {
        open: 32,
        limit: 32,
    }
    .to_sdk()
}

fn dial(endpoint: SocketAddr) -> Dial {
    Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    }
}

/// What a stand-in daemon saw, and how it treats the query.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    /// Connections currently open on the stand-in daemon.
    live: std::sync::Mutex<usize>,
    live_changed: std::sync::Condvar,
    /// The connections whose Hello the stand-in read.
    hellos: AtomicUsize,
    queries: AtomicUsize,
    ended: AtomicBool,
    ended_count: AtomicUsize,
    fenced: AtomicBool,
}

/// How the stand-in answers the capacity query.
#[derive(Clone, Copy)]
enum Behavior {
    /// With the model.
    Model,
    /// Never: it trickles one byte every `TRICKLE` until the far side closes
    /// the socket (`Seen::fenced`).
    Trickle,
    /// With the model, but a session's end gets no answer: the connection is
    /// held open and silent until the far side closes it.
    SilentEnd,
}

const TRICKLE: Duration = Duration::from_millis(200);

/// A stand-in daemon at its own loopback port.
fn daemon(answer: Behavior) -> (SocketAddr, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let counted = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            counted.connections.fetch_add(1, Ordering::SeqCst);
            *counted.live.lock().unwrap_or_else(|p| p.into_inner()) += 1;
            let seen = counted.clone();
            std::thread::spawn(move || {
                serve(stream, answer, &seen);
                *seen.live.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
                seen.live_changed.notify_all();
            });
        }
    });
    (endpoint, seen)
}

/// One stand-in connection: its Hello, then each call's answer; a query ends
/// the session when the caller sends its end.
fn serve(stream: TcpStream, answer: Behavior, seen: &Seen) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    // kept for a trickling daemon: ciphertext is the channel's to write
    let mut raw = stream.try_clone().ok();
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = Call::decode(bytes) else { break };
        let id = call.id;
        let reply = match call.request {
            Request::Hello(_) => {
                seen.hellos.fetch_add(1, Ordering::SeqCst);
                Reply::Hello(DaemonStatus {
                    instance: DAEMON_INSTANCE,
                    phase: DaemonPhase::ControlReady,
                    overlay_sqlite: Some("3.51.0".into()),
                    store_sqlite: Some("3.51.0".into()),
                    store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                    build: layerfs_protocol::daemon::DaemonBuild {
                        stamp: "unknown".to_owned(),
                        sha256: [0; 32],
                    },
                })
            }
            Request::EndSession => {
                seen.ended.store(true, Ordering::SeqCst);
                seen.ended_count.fetch_add(1, Ordering::SeqCst);
                if matches!(answer, Behavior::SilentEnd) {
                    // bounded by this stand-in's own 10 s read wait
                    let _ = channel.receive.receive();
                    break;
                }
                Reply::SessionEnded
            }
            Request::Sdk(sdk) if sdk.method == OPERATION => {
                seen.queries.fetch_add(1, Ordering::SeqCst);
                if matches!(answer, Behavior::Trickle) {
                    if let Some(raw) = raw.as_mut() {
                        trickle(raw, seen);
                    }
                    break;
                }
                Reply::Sdk(model())
            }
            _ => continue,
        };
        if channel
            .send
            .send(&Answer { id, reply }.encode().unwrap())
            .is_err()
        {
            break;
        }
    }
}

/// Keeps the far side waiting without ever completing a record, until it ends
/// the connection itself: the length of a valid record of 64 bytes, then one
/// byte of it at a time.
fn trickle(raw: &mut TcpStream, seen: &Seen) {
    let _ = raw.write_all(&64u16.to_be_bytes());
    for _ in 0..40 {
        std::thread::sleep(TRICKLE);
        if raw.write_all(&[0u8]).and_then(|()| raw.flush()).is_err() {
            seen.fenced.store(true, Ordering::SeqCst);
            return;
        }
    }
}

/// Sandbox `s1`'s folder in `home`, recording the daemon keys its queries
/// read (`control.json`).
fn sandbox_folder(home: &Path, endpoint: SocketAddr, registered: bool) {
    let dir = paths::sandbox_dir(home, "s1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let keys = SdkValue::map([
        ("endpoint", t(&endpoint.to_string())),
        ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
        (
            "peer",
            SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
        ),
        ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
    ]);
    keys::save_daemon_keys(&dir, &keys).unwrap();
    if registered {
        // records layout 4: the environment, and its daemon of Store `shop`
        let record = SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("s1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s-1")),
            ("environment", SdkValue::map([("name", t("layerfs-0-s1"))])),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("state", t("started")),
                ])]),
            ),
        ]);
        layerfs_home::record::file::write_record(&dir.join("record.json"), &record).unwrap();
        let daemon = dir.join("daemon").join("shop");
        std::fs::create_dir_all(&daemon).unwrap();
        layerfs_home::record::file::write_record(
            &daemon.join("record.json"),
            &SdkValue::map([("name", t("layerfs-0-s1"))]),
        )
        .unwrap();
        // the incarnation this process's state is of
        keys::save_daemon_keys(&daemon, &keys).unwrap();
    }
}

fn record(name: &str) -> SandboxRecord {
    SandboxRecord::from_record(name, SdkValue::map([]))
}

#[test]
fn a_query_ends_its_control_session() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let home = tempdir("session");
    sandbox_folder(&home, endpoint, false);
    let got = capacity::read(&home, &record("s1"), endpoint).unwrap();
    assert_eq!(got.open, 32);
    assert_eq!(got.limit, 32);
    // the one conversation ended before the socket was dropped, which the
    // daemon would otherwise log as an unexpected end
    assert!(seen.ended.load(Ordering::SeqCst), "no EndSession was sent");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_trickling_daemon_is_fenced_at_the_deadline() {
    let (endpoint, seen) = daemon(Behavior::Trickle);
    let home = tempdir("trickle");
    sandbox_folder(&home, endpoint, false);
    let at = Instant::now();
    let refused = capacity::read(&home, &record("s1"), endpoint).err();
    let elapsed = at.elapsed();
    assert!(refused.is_some(), "{refused:?}");
    assert!(
        elapsed >= capacity::WAIT,
        "refused before its deadline: {refused:?} after {elapsed:?}"
    );
    assert!(
        elapsed < capacity::WAIT + Duration::from_millis(1500),
        "the read outlived its deadline: {elapsed:?}"
    );
    // the socket was shut down, not merely abandoned: the daemon's own write
    // failed
    let until = Instant::now() + Duration::from_secs(3);
    while !seen.fenced.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        seen.fenced.load(Ordering::SeqCst),
        "the fence did not close the connection"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_pooled_read_takes_no_second_connection() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    let one = capacity::lent(&controls).unwrap();
    let two = capacity::lent(&controls).unwrap();
    assert_eq!(CapacityModel::parse(&one).open, 32);
    assert_eq!(CapacityModel::parse(&two).limit, 32);
    // both reads went over the one connection the pool holds, so a get takes
    // a single control slot for the list and the capacity read together
    assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
    assert_eq!(seen.queries.load(Ordering::SeqCst), 2);
}

#[test]
fn the_worker_s_side_reads_the_capacity_model() {
    let _registry = registry();
    let (endpoint, seen) = daemon(Behavior::Model);
    let home = tempdir("worker");
    std::fs::create_dir_all(&home).unwrap();
    sandbox_folder(&home, endpoint, true);
    // the request a machine's worker decodes (`sandbox.host`) and the host
    // operation it runs: no Store is opened and no image is loaded
    let host = Host {
        home: home.clone(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("s1".to_owned()),
        store_record: None,
        store_path: None,
        deploy: None,
        postgresql: None,
        message: Message::Absent,
        reach_hint: None,
        others: Vec::new(),
    };
    // the daemon this process reaches, as a mount that started it leaves it
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host).unwrap();
    let state = layerfs_sandbox::lifecycle::registry::SandboxState {
        id: "s1".to_owned(),
        store: "shop".to_owned(),
        name: "layerfs-0-s1".to_owned(),
        directory: directory.clone(),
        runtime: None,
        daemon: None,
        workspaces: 4,
        identity: layerfs_sandbox::CommandIdentity {
            uid: 1000,
            gid: 1000,
        },
        controls: Controls::new(dial(endpoint).open().unwrap(), dial(endpoint)),
        mounts: Default::default(),
    };
    (layerfs_sandbox::lifecycle::registry::SANDBOXES.lock())
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert((directory, "shop".to_owned()), Arc::new(state));
    let answer =
        layerfs_sandbox::route::machine::dispatch::call(host, HostCall::Capacity, &NoDrain);
    // the call left its Sandbox live in this process's table: it goes,
    // with its pooled connection, before anything is asserted
    let real = home.canonicalize().unwrap();
    let live = layerfs_sandbox::lifecycle::registry::SANDBOXES.lock();
    live.unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|(directory, _), _| !directory.starts_with(&home) && !directory.starts_with(&real));
    let answer = answer.unwrap();
    let model = CapacityModel::parse(&answer);
    assert_eq!(model.open, 32, "{answer:?}");
    assert_eq!(model.limit, 32, "{answer:?}");
    assert_eq!(seen.queries.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_exiting_process_ends_its_idle_sessions() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    capacity::lent(&controls).unwrap();
    assert!(!seen.ended.load(Ordering::SeqCst));
    // the one idle connection is asked to end its session and closed: the
    // daemon is not left reading a dropped socket (layerfs-project#181)
    let ended = controls.end_idle(Instant::now() + Duration::from_secs(2));
    assert_eq!(ended, 1);
    assert!(seen.ended.load(Ordering::SeqCst), "no EndSession was sent");
    // nothing is idle now, so a second end sends nothing
    assert_eq!(
        controls.end_idle(Instant::now() + Duration::from_secs(2)),
        0
    );
    // and the pool is whole: a later call opens a connection of its own
    let answer = capacity::lent(&controls).unwrap();
    assert_eq!(CapacityModel::parse(&answer).open, 32);
    assert_eq!(seen.connections.load(Ordering::SeqCst), 2);
}

#[test]
fn a_process_ends_the_sessions_of_the_sandboxes_it_reached() {
    use layerfs_sandbox::lifecycle::registry::{
        end_idle_sessions, SandboxState, SANDBOXES, SESSION_END,
    };
    let _registry = registry();
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    // a daemon this process reached
    let directory = tempdir("registry");
    let state = Arc::new(SandboxState {
        id: "s1".to_owned(),
        store: "shop".to_owned(),
        name: "layerfs-00000000-s1".to_owned(),
        directory: directory.clone(),
        runtime: None,
        daemon: None,
        workspaces: 16,
        identity: layerfs_sandbox::CommandIdentity {
            uid: 1000,
            gid: 1000,
        },
        controls: Controls::new(first, dial),
        mounts: Default::default(),
    });
    let key = (directory.clone(), "shop".to_owned());
    SANDBOXES.lock().unwrap().insert(key.clone(), state);
    let at = Instant::now();
    assert_eq!(end_idle_sessions(SESSION_END), 1);
    assert!(at.elapsed() < SESSION_END + Duration::from_millis(500));
    assert!(seen.ended.load(Ordering::SeqCst), "no EndSession was sent");
    assert_eq!(end_idle_sessions(SESSION_END), 0);
    SANDBOXES.lock().unwrap().remove(&key);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn ending_idle_sessions_leaves_a_lent_connection_alone() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    let mut lease = controls.lend().unwrap();
    assert_eq!(
        controls.end_idle(Instant::now() + Duration::from_secs(2)),
        0
    );
    assert!(!seen.ended.load(Ordering::SeqCst));
    // the call that holds it still gets its answer on the same connection
    operator::call(&mut lease, OPERATION, SdkValue::Null).unwrap();
    assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
}

#[test]
fn ending_idle_sessions_is_bounded_by_its_deadline() {
    // a daemon that accepts the end and never answers it
    let (endpoint, seen) = daemon(Behavior::SilentEnd);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    let at = Instant::now();
    let ended = controls.end_idle(at + Duration::from_millis(250));
    let elapsed = at.elapsed();
    assert_eq!(ended, 0);
    assert!(
        elapsed < Duration::from_millis(1500),
        "the end outlived its deadline: {elapsed:?}"
    );
    // a deadline that already passed sends nothing at all
    let (endpoint, late) = daemon(Behavior::Model);
    let dial = self::dial(endpoint);
    let controls = Controls::new(dial.open().unwrap(), dial);
    assert_eq!(controls.end_idle(Instant::now()), 0);
    assert!(!late.ended.load(Ordering::SeqCst));
    assert!(seen.ended.load(Ordering::SeqCst), "the end was never sent");
}

#[test]
fn a_fenced_connection_is_not_lent_again() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    {
        let lease = controls.lend().unwrap();
        // the fence's end, outside any exchange: the channel is shut down
        // while this `Control` never saw a call fail, which is the window
        // between a returned reply and `drop(fence)`
        lease.close_handle().unwrap().close().unwrap();
        assert!(
            lease.is_failed(),
            "a channel a fence closed was still reported healthy"
        );
    }
    // and the pool closed it rather than lending it again: the next read
    // opens a connection and answers, instead of reporting the dead one
    let answer = capacity::lent(&controls).unwrap();
    assert_eq!(CapacityModel::parse(&answer).open, 32);
    assert_eq!(seen.connections.load(Ordering::SeqCst), 2);
}

#[test]
fn excess_idle_connections_are_closed_on_return() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let controls = Controls::new(dial.open().unwrap(), dial);
    let leases = (0..4).map(|_| controls.lend().unwrap()).collect::<Vec<_>>();
    assert_eq!(seen.connections.load(Ordering::SeqCst), 4);
    assert_eq!(*seen.live.lock().unwrap(), 4);
    drop(leases);

    assert_eq!(seen.ended_count.load(Ordering::SeqCst), 3);
    let (live, _) = seen
        .live_changed
        .wait_timeout_while(seen.live.lock().unwrap(), Duration::from_secs(2), |count| {
            *count > 1
        })
        .unwrap();
    assert_eq!(*live, 1);
    drop(live);

    // Next call reuses the single idle connection instead of opening a fifth.
    capacity::lent(&controls).unwrap();
    assert_eq!(seen.connections.load(Ordering::SeqCst), 4);
    assert_eq!(
        controls.end_idle(Instant::now() + Duration::from_secs(2)),
        1
    );
}

#[test]
fn a_quarantined_connection_attempts_nothing() {
    let (endpoint, seen) = daemon(Behavior::Model);
    let dial = dial(endpoint);
    let first = dial.open().unwrap();
    let controls = Controls::new(first, dial);
    let mut lease = controls.lend().unwrap();
    lease.close_handle().unwrap().close().unwrap();
    // the call a pooled lease would make next: refused before sending, so it
    // is not an attempt whose effect is unknown
    let error = operator::call(&mut lease, OPERATION, SdkValue::Null).unwrap_err();
    match error {
        SdkError::Operation(failure) => match failure.cause {
            OperationCause::Exchange(channel) => {
                assert!(
                    !channel.attempted,
                    "a closed channel was reported attempted"
                );
                assert_eq!(channel.phase, ControlPhase::Encode);
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    assert_eq!(seen.queries.load(Ordering::SeqCst), 0);
}

/// A close here has no mounted Workspace to drain.
pub(crate) struct NoDrain;

impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(
        &self,
        _: &layerfs_sandbox::route::machine::Host,
        _: &str,
        _: &layerfs_store::data::project::record::discovery::Guard,
    ) {
    }
}

/// `what`'s outcome: an answer, or its refusal.
fn refusal_of<T>(what: &str, outcome: Result<T, SdkRefusal>) -> String {
    match outcome {
        Ok(_) => format!("{what}=answered"),
        Err(refusal) => format!("{what}={} {}", refusal.code, refusal.message),
    }
}

/// Waits until the stand-in accepted `connections` connections.
fn accepted(seen: &Seen, connections: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while seen.connections.load(Ordering::SeqCst) < connections && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// In the copy: its pool's reads under the limit, then the same once the
/// limit is gone.
fn fence_copy(copy: &thread_limit::Copy) {
    let home = copy.arg();
    let keys = keys::daemon_keys(&paths::sandbox_dir(&home, "s1"))
        .unwrap()
        .unwrap();
    let endpoint: SocketAddr = keys.get_text("endpoint").unwrap().parse().unwrap();
    let dial = dial(endpoint);
    let controls = Controls::new(dial.open().unwrap(), dial.clone());
    capacity::lent(&controls).unwrap();
    copy.ready();
    let lent = refusal_of("lent", capacity::lent(&controls));
    let opened = refusal_of("opened", dial.open_within(capacity::WAIT).map(|_| ()));
    let at = Instant::now();
    let ended = controls.end_idle(at + Duration::from_secs(2));
    let took = at.elapsed().as_millis();
    copy.limited(format!("ended={ended} took={took}ms|{lent}|{opened}"));
    let read = match capacity::lent(&controls) {
        Ok(answer) => {
            let model = CapacityModel::parse(&answer);
            format!("open={} limit={}", model.open, model.limit)
        }
        Err(refusal) => format!("{}: {}", refusal.code, refusal.message),
    };
    copy.restored(read);
}

/// A fence thread the OS refused to start is the read's refusal
/// (layerfs-project#213): nothing is sent, a connection that cannot be
/// fenced opens with no hello, and an idle end that cannot be fenced closes
/// its connection unfenced. The same pool reads once threads are admitted.
/// The stand-in daemon runs in the parent, so it keeps answering the copy.
#[test]
fn thread_limit_a_fence_the_os_refused_refuses_the_read_unsent() {
    if let Some(copy) = thread_limit::copy("daemon-fence") {
        return fence_copy(&copy);
    }
    let (endpoint, seen) = daemon(Behavior::Model);
    let home = tempdir("limit");
    sandbox_folder(&home, endpoint, false);
    let Some(mut parent) = thread_limit::Parent::start(
        "daemon-fence",
        "capacity_read::thread_limit_a_fence_the_os_refused_refuses_the_read_unsent",
        &home,
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        std::fs::remove_dir_all(home).unwrap();
        return;
    };
    let saw = || {
        (
            seen.hellos.load(Ordering::SeqCst),
            seen.queries.load(Ordering::SeqCst),
            seen.connections.load(Ordering::SeqCst),
            seen.ended.load(Ordering::SeqCst),
        )
    };
    parent.deny();
    let line = parent.limited();
    let (ended, refused) = line.split_once('|').unwrap_or_else(|| panic!("{line}"));
    let took = ended
        .strip_prefix("ended=0 took=")
        .and_then(|took| took.strip_suffix("ms"))
        .and_then(|took| took.parse::<u128>().ok())
        .unwrap_or_else(|| panic!("the idle end waited for an exchange: {line}"));
    assert!(took < 500, "the idle end waited for an exchange: {line}");
    assert!(
        refused.starts_with("lent=Unavailable the capacity read could not be fenced (")
            && refused.contains("os error 11)"),
        "{line}"
    );
    assert!(
        refused
            .contains("|opened=Unavailable the Sandbox's daemon connection could not be fenced ("),
        "{line}"
    );
    accepted(&seen, 2);
    assert_eq!(
        saw(),
        (1, 1, 2, false),
        "something was sent under the limit"
    );
    let line = parent.restored();
    assert_eq!(line, "open=32 limit=32");
    accepted(&seen, 3);
    assert_eq!(saw(), (2, 2, 3, false));
    parent.finish();
    std::fs::remove_dir_all(home).unwrap();
}
