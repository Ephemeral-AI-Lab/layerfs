//! A recovering caller dials once per phase. The first close must
//! return its slot before the second connection reaches the service.
use super::{test_daemon, Running};
use crate::{fixture, test_store};
use layerfs_protocol::{
    daemon::{Answer, Call, ControlCode, DaemonPhase, HelloRequest, Reply, Request},
    duplex::Connection,
};
use std::time::{Duration, Instant};

fn exchange(conn: &mut Connection, id: u64, request: Request) -> Reply {
    let call = Call { id, request };
    conn.send.send(&call.encode().unwrap()).unwrap();
    let answer = Answer::decode(conn.receive.receive().unwrap()).unwrap();
    assert_eq!(answer.id, id);
    answer.reply
}

fn hello(mut conn: Connection, phase: DaemonPhase) -> Connection {
    let request = Request::Hello(HelloRequest {
        expected_instance: None,
        wait_for_store: false,
    });
    assert!(matches!(exchange(&mut conn, 1, request), Reply::Hello(state) if state.phase == phase));
    conn
}

#[test]
#[ignore = "private NTFS or PostgreSQL Store and the matching Windows service"]
fn a_full_pool_serves_both_halves_of_unmount() {
    let (store, branch) = test_store::seed("nfs_full", "main");
    let dir = std::env::temp_dir().join(format!("win-nfs-{}-full", std::process::id()));
    let (process, dial) = fixture::control_listener(&test_daemon(), store, &dir, (501, 20), false);
    let mut app = Running::hello(process, dial());
    let token = app.bind(branch, 102);
    let (mount, mut client, root) = app.export(token, true);
    assert!(client.getattr(&root).is_ok());
    drop(client);
    app.finish(token, mount);

    let mut held: Vec<_> = (1..fixture::CONTROL_SLOTS)
        .map(|_| hello(dial(), DaemonPhase::ControlReady))
        .collect();
    let recover = |request| {
        let mut conn = hello(dial(), DaemonPhase::Recovery);
        let reply = exchange(&mut conn, 2, request);
        conn.receive.wait_peer_end().unwrap();
        reply
    };
    let Reply::Revoked(id, ticket) = recover(Request::RevokeForUnmount(token)) else {
        panic!("expected revocation");
    };
    assert_eq!(id, token);
    assert!(matches!(
        recover(Request::DetachRevoked(token, ticket)),
        Reply::UnmountPending(id, _) if id == token
    ));

    // Admission and eventual logical release are separate observations.
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        match app.call(Request::Status(token)) {
            Reply::Status(s) if s.token == token => {}
            Reply::Refused(r)
                if r.code == ControlCode::Busy && r.detail == "Workspace cleanup pending" => {}
            Reply::Refused(r) => {
                assert_eq!(r.code, ControlCode::Missing);
                assert!(!dir
                    .join(format!("{}.sqlite", token.namespace))
                    .try_exists()
                    .unwrap());
                break;
            }
            _ => panic!("unexpected release state"),
        }
        assert!(Instant::now() < end, "logical release still pending");
        std::thread::sleep(Duration::from_millis(10));
    }
    for conn in &mut held {
        assert!(matches!(
            exchange(conn, 2, Request::Locate(token.workspace)),
            Reply::Refused(r) if r.code == ControlCode::Missing
        ));
    }
    app.process.terminate();
    println!("CHECK recovery closed and redialed once with all ordinary slots still occupied");
}
