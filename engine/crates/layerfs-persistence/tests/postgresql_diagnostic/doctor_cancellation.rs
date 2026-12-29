//! Cancellation signals interrupt actual connection/preflight work, without sleeps.
use crate::pg_doctor;
use layerfs_persistence::{
    diagnostic::{Options, Outcome},
    PostgresSelection,
};
use pg_doctor::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
#[test]
fn pre_cancelled_connection_does_not_resolve_or_open_any_socket() {
    let cancelled = AtomicBool::new(true);
    let selection = PostgresSelection::new(
        "postgresql://unused@must-not-resolve.invalid/unused",
        "unused",
    );
    let mut out = Vec::new();
    layerfs_persistence::diagnostic::postgresql_connection(
        &selection,
        BINDING,
        Options {
            cancelled: Some(&cancelled),
            ..Options::default()
        },
        &mut |_, _, _| panic!("pre-cancelled request reached resolver"),
        &mut |o| out.push(o),
    )
    .unwrap();
    assert!(has(&out, "store.connection.cancelled", Outcome::Unknown));
    no_corruption(&out);
}
#[derive(Clone, Copy)]
enum Stall {
    Tls,
    Authentication,
    Prepare,
}

fn signal_from_stalled_peer(stage: Stall) {
    let tls = matches!(stage, Stall::Tls);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let peer = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(2);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                {
                    std::thread::yield_now()
                }
                Err(_) => return false,
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        if tls {
            let mut request = [0; 8];
            if socket.read_exact(&mut request).is_err() {
                return false;
            }
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
            if socket.write_all(b"S").is_err() {
                return false;
            }
            let mut hello = [0; 4096];
            if !matches!(socket.read(&mut hello),Ok(n)if n>0) {
                return false;
            }
        } else {
            let mut length = [0; 4];
            if socket.read_exact(&mut length).is_err() {
                return false;
            }
            let length = u32::from_be_bytes(length) as usize;
            if !(8..=4096).contains(&length) {
                return false;
            }
            let mut startup = vec![0; length - 4];
            if socket.read_exact(&mut startup).is_err() {
                return false;
            }
        }
        if matches!(stage, Stall::Prepare) {
            // AuthenticationOk and ReadyForQuery. Wait for Parse so the
            // cancellation is raised inside SQL, after the admission checks.
            socket
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .unwrap();
            let mut tag = [0];
            socket.read_exact(&mut tag).unwrap();
            assert_eq!(tag, [b'P']);
        }
        signal.store(true, Ordering::Relaxed);
        let mut bytes = [0; 4096];
        loop {
            match socket.read(&mut bytes) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    });
    let selected = PostgresSelection::new(
        format!(
            "postgresql://unused@{address}/unused?sslmode={}",
            if tls { "require" } else { "disable" }
        ),
        "unused",
    );
    let start = Instant::now();
    let mut out = Vec::new();
    layerfs_persistence::diagnostic::postgresql_connection(
        &selected,
        BINDING,
        Options {
            cancelled: Some(&cancelled),
            deadline: None,
            ..Options::default()
        },
        &mut resolver,
        &mut |o| out.push(o),
    )
    .unwrap();
    assert!(start.elapsed() < Duration::from_millis(1500));
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(peer.join().unwrap(),"actual peer observed startup/ClientHello, signalled cancellation and independently observed socket EOF");
    if matches!(stage, Stall::Prepare) {
        assert!(has(&out, "store.connection.authentication", Outcome::Pass));
        assert!(has(
            &out,
            "store.connection.cancellation.release",
            Outcome::Unknown
        ));
        assert!(has(&out, "store.connection.cancelled", Outcome::Unknown));
    } else {
        assert!(has(&out, "store.connection.transport", Outcome::Unknown));
    }
    no_corruption(&out);
}
#[test]
fn cancellation_during_stalled_authentication_closes_socket() {
    signal_from_stalled_peer(Stall::Authentication);
}
#[test]
fn cancellation_during_stalled_tls_closes_socket() {
    signal_from_stalled_peer(Stall::Tls);
}
#[test]
fn cancellation_during_preflight_prepare_reports_unconfirmed_release() {
    signal_from_stalled_peer(Stall::Prepare);
}
/// The server can take the one cancellation twice, the second time for the
/// `ROLLBACK` after it. The doctor then says that the release was not
/// acknowledged, which is true. So not each of three has to be
/// acknowledged, but each has to release the server's work.
#[test]
fn blocked_preflight_identity_query_is_cancelled_and_backend_work_is_released() {
    let Some(mut f) = Fixture::new("preflight_cancel") else {
        return;
    };
    let acknowledged = [(); 3].map(|()| cancel_blocked_preflight(&mut f));
    assert!(acknowledged.contains(&true), "{acknowledged:?}");
}
/// Cancels a connection check whose preflight query waits for a lock; whether
/// the server acknowledged the release.
fn cancel_blocked_preflight(f: &mut Fixture) -> bool {
    let before = f.fingerprint();
    let app = f.selection.schema.clone();
    let mut selected = f.selection.clone();
    selected.url = conninfo::with_option(&selected.url, "application_name", &app);
    f.admin
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE {}.history_meta IN ACCESS EXCLUSIVE MODE",
            f.selection.schema
        ))
        .unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let monitor_url = f.selection.url.clone();
    let monitor_app = app.clone();
    let monitor = std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&monitor_url, postgres::NoTls).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let blocked:bool=client.query_one("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND state='active' AND wait_event_type='Lock')",&[&monitor_app]).unwrap().get(0);
            if blocked {
                signal.store(true, Ordering::Relaxed);
                return true;
            }
            if Instant::now() >= until {
                signal.store(true, Ordering::Relaxed);
                return false;
            }
            std::thread::yield_now();
        }
    });
    let start = Instant::now();
    let mut out = Vec::new();
    layerfs_persistence::diagnostic::postgresql_connection(
        &selected,
        BINDING,
        Options {
            deadline: None,
            cancelled: Some(&cancelled),
            ..Options::default()
        },
        &mut resolver,
        &mut |o| out.push(o),
    )
    .unwrap();
    assert!(
        monitor.join().unwrap(),
        "independent backend monitor observed actual lock wait before cancellation"
    );
    assert!(start.elapsed() < Duration::from_millis(1500));
    let release = "store.connection.cancellation.release";
    let acknowledged = has(&out, release, Outcome::Pass);
    assert!(
        acknowledged || has(&out, release, Outcome::Unknown),
        "{out:?}"
    );
    no_corruption(&out);
    let count:i64=f.admin.query_one("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND (backend_xmin IS NOT NULL OR wait_event_type='Lock')",&[&app]).unwrap().get(0);
    assert_eq!(count, 0, "actual preflight query and snapshot released");
    f.admin.batch_execute("ROLLBACK").unwrap();
    assert_eq!(before, f.fingerprint());
    acknowledged
}
// A pinned session still uses the relay. Preserve unwind and cancellation
// isolation when its observer panics before a normal completion.
#[test]
fn observer_panic_unwinds_pinned_relay_without_setting_caller_flag() {
    let Some(f) = Fixture::new("panic_pinned") else {
        return;
    };
    let reader = f.reader();
    let cancelled = AtomicBool::new(false);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = reader.diagnose(
            Options {
                cancelled: Some(&cancelled),
                ..Options::default()
            },
            &mut |o| {
                if o.id == "store.snapshot" {
                    panic!("pinned observer");
                }
            },
        );
    }));
    let panic = result.expect_err("the pinned observer must unwind");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"pinned observer"));
    assert!(!cancelled.load(Ordering::Relaxed));
}

#[test]
fn observer_panic_unwinds_preflight_without_setting_caller_flag() {
    let Some(f) = Fixture::new("panic_watch") else {
        return;
    };
    let cancelled = AtomicBool::new(false);
    let start = Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = layerfs_persistence::diagnostic::postgresql_connection(
            &f.selection,
            BINDING,
            Options {
                cancelled: Some(&cancelled),
                ..Options::default()
            },
            &mut resolver,
            &mut |o| {
                if o.id == "store.connection.authentication" {
                    panic!("expected private fixture observer panic")
                }
            },
        );
    }));
    assert!(result.is_err());
    assert!(!cancelled.load(Ordering::Relaxed));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "the preflight session must close promptly when its observer unwinds"
    );
}
