//! Independent acceptance checks for the client pool's single idle slot.
// The Unix Sandbox capacity monitor owns this pool.
#![cfg(unix)]
use layerfs_protocol::daemon::{
    Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus, Reply, Request, StoreSession, OPERATION,
};
use layerfs_protocol::duplex;
use layerfs_protocol::duplex::admission::{self, AdmissionNotice, AdmissionReason};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::route::daemon::channel::operator;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::status::capacity;
use layerfs_sandbox::SdkError;
use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    live: usize,
    ended: usize,
    connections: usize,
    queries: usize,
}

struct Seen {
    counts: Mutex<Counts>,
    changed: Condvar,
}

impl Seen {
    fn new() -> Self {
        Self {
            counts: Mutex::new(Counts::default()),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wait_for(&self, within: Duration, predicate: impl Fn(&Counts) -> bool) -> Counts {
        let deadline = Instant::now() + within;
        let mut counts = self.lock();
        loop {
            if predicate(&counts) || Instant::now() >= deadline {
                return *counts;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            counts = self
                .changed
                .wait_timeout(counts, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

struct LiveGuard {
    seen: Arc<Seen>,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        let mut counts = self.seen.lock();
        counts.live -= 1;
        self.seen.changed.notify_all();
    }
}

fn stand_in_daemon() -> (SocketAddr, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::new());
    let counted = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            {
                let mut counts = counted.lock();
                counts.connections += 1;
                counts.live += 1;
                counted.changed.notify_all();
            }
            let seen = counted.clone();
            std::thread::spawn(move || {
                let _guard = LiveGuard { seen: seen.clone() };
                serve(stream, seen);
            });
        }
    });
    (endpoint, seen)
}

fn serve(stream: TcpStream, seen: Arc<Seen>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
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
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
                store_session: StoreSession::Unknown,
                build: DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::EndSession => {
                let mut counts = seen.lock();
                counts.ended += 1;
                seen.changed.notify_all();
                Reply::SessionEnded
            }
            Request::Sdk(sdk) if sdk.method == OPERATION => {
                let open = {
                    let mut counts = seen.lock();
                    counts.queries += 1;
                    counts.live as i64
                };
                Reply::Sdk(SdkValue::map([
                    ("open", SdkValue::Int(open)),
                    ("limit", SdkValue::Int(32)),
                ]))
            }
            _ => Reply::Sdk(SdkValue::Null),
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

fn dial(endpoint: SocketAddr) -> Dial {
    Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    }
}

#[test]
fn pool_keeps_one_idle_connection_and_closes_excess_on_return() {
    let (endpoint, seen) = stand_in_daemon();
    let dial = dial(endpoint);
    let controls = Controls::new(dial.open().unwrap(), dial);
    let leases: Vec<_> = (0..5).map(|_| controls.lend().unwrap()).collect();
    let borrowed = seen.wait_for(Duration::from_secs(2), |c| {
        c.connections == 5 && c.live == 5
    });
    assert_eq!(borrowed.connections, 5, "{borrowed:?}");
    assert_eq!(borrowed.live, 5, "{borrowed:?}");

    let barrier = Arc::new(Barrier::new(5));
    let at = Instant::now();
    std::thread::scope(|scope| {
        for lease in leases {
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                drop(lease);
            });
        }
    });
    assert!(
        at.elapsed() < Duration::from_secs(5),
        "returning leases took {:?}",
        at.elapsed()
    );

    let returned = seen.wait_for(Duration::from_secs(3), |c| c.ended == 4 && c.live == 1);
    assert_eq!(returned.ended, 4, "{returned:?}");
    assert_eq!(returned.live, 1, "{returned:?}");
    assert_eq!(returned.connections, 5, "{returned:?}");

    let answer = capacity::lent(&controls).unwrap();
    let SdkValue::Map(fields) = &answer else {
        panic!("capacity is not a map: {answer:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{answer:?}");
    assert_eq!(answer.get_int("open"), Some(1), "{answer:?}");
    assert_eq!(answer.get_int("limit"), Some(32), "{answer:?}");
    let queried = seen.wait_for(Duration::from_secs(2), |c| c.queries == 1);
    assert_eq!(queried.queries, 1, "{queried:?}");
    assert_eq!(queried.connections, 5, "{queried:?}");

    let idle = controls.end_idle(Instant::now() + Duration::from_secs(2));
    assert_eq!(idle, 1, "the pool did not hold exactly one idle connection");
    let closed = seen.wait_for(Duration::from_secs(3), |c| c.live == 0);
    assert_eq!(closed.live, 0, "{closed:?}");
    assert_eq!(closed.connections, 5, "{closed:?}");
}

#[test]
fn operator_refuses_the_removed_reclaim_method() {
    let (endpoint, seen) = stand_in_daemon();
    let dial = dial(endpoint);
    let controls = Controls::new(dial.open().unwrap(), dial);
    let mut lease = controls.lend().unwrap();
    let error = operator::call(&mut lease, "backend.daemon.reclaim", SdkValue::Null)
        .expect_err("backend.daemon.reclaim was accepted");
    match error {
        SdkError::Refused(refusal) => {
            assert_eq!(refusal.code, "UnknownMethod", "{refusal:?}");
            assert!(
                refusal.message.contains("backend.daemon.reclaim"),
                "{refusal:?}"
            );
        }
        other => panic!("unexpected refusal: {other:?}"),
    }
    let snapshot = seen.wait_for(Duration::from_millis(300), |c| c.queries > 0);
    assert_eq!(snapshot.queries, 0, "{snapshot:?}");
    assert_eq!(snapshot.connections, 1, "{snapshot:?}");
}

#[test]
fn capacity_refusal_detail_drops_old_slot_and_retained_counts() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let notice = AdmissionNotice::new(AdmissionReason::NoPoolSlot, 3, 0, 1);
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            if admission::write(&mut stream, &notice).is_err() {
                continue;
            }
            let mut sink = [0u8; 512];
            let _ = stream.read(&mut sink);
        }
    });
    let refusal = dial(endpoint)
        .open_within(Duration::from_secs(2))
        .err()
        .expect("a full daemon admitted a connection");
    assert_eq!(refusal.code, "Capacity", "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("resource"),
        Some("daemon_control_slot"),
        "{refusal:?}"
    );
    for gone in ["pool_vacant", "reserved_vacant", "retained"] {
        assert!(
            refusal.detail.get(gone).is_none(),
            "{gone} still present in {:?}",
            refusal.detail
        );
    }
}
