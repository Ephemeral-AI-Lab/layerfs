//! Windows must preserve shared publication, conflict and failure knowledge.
use super::*;

impl Offered {
    fn published_file(&self, daemon: &Daemon, name: &str, bytes: &[u8]) {
        {
            let mut wire = client::Client::connect((self.host, self.port).into(), ANON, ANON);
            let root = wire.mnt(&format!("/{}", self.share));
            let (file, attr) = wire.lookup(&root, name.as_bytes()).unwrap();
            assert_eq!(attr.size, bytes.len() as u64);
            assert_eq!(wire.read_all(&file, 8192), bytes);
        }
        // Only the synchronous wire client above acquired this reader.
        self.close_verified_export(daemon);
        self.end(daemon);
    }
}

#[test]
#[ignore = "needs Windows Client for NFS, three free slots and isolated test Store"]
fn published_but_client_still_in_use() {
    let (_store, _temp, mut first) = session("clientbusy");
    let mut a = Offered::open(&first, 188, true);
    let mut b = Offered::open(&first, 189, true);
    a.write("peer.bin", b"peer version");
    b.write("my.bin", b"local version");
    let earlier = a.online(&first, &["peer.bin"], "first");
    // An application still holds this client's file. A replacement cannot
    // promise fresh Windows data while the redirector remains in use.
    let reader = fs::File::open(b.root.join("my.bin")).unwrap();
    let answer = first.install(&b.writers(&["my.bin"]), &["commit", &b.ws], Some("Failed"));
    assert_eq!(answer.get_text("publication"), Some("committed"));
    let head = answer
        .get_text("commit")
        .expect("known publication lost")
        .to_owned();
    assert_ne!(head, earlier);
    assert!(answer.get_text("message").unwrap().contains("idle"));
    b.head = head;
    b.status(&first);
    println!("CHECK known publication preserved while old reader prevents idle");
    drop(reader);
    let independent = Offered::open(&first, 190, false);
    assert_eq!(independent.head, b.head);
    independent.published_file(&first, "my.bin", b"local version");
    println!("CHECK independent reader verifies publication without replay");
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| b.drain(&first, "my.bin"));
        a.drain(&first, "peer.bin");
        peer.join().unwrap();
    });
    a.end(&first);
    b.end(&first);
    first.process.terminate();
}

#[test]
#[ignore = "needs Windows Client for NFS, four free slots and isolated test Store"]
fn conflict_then_resolution() {
    let (_store, _temp, mut first) = session("conflict");
    let mut a = Offered::open(&first, 191, true);
    let mut b = Offered::open(&first, 192, true);
    let file = "note.txt";
    a.write(file, b"left version\n");
    b.write(file, b"right version\n");
    let current = a.online(&first, &[file], "left");
    let conflict = first.install(&b.writers(&[file]), &["commit", &b.ws], Some("Conflict"));
    assert_eq!(conflict.get_text("commit"), Some(current.as_str()));
    assert_eq!(
        conflict.get("conflicts"),
        Some(&SdkValue::List(vec![SdkValue::text(format!("/{file}"))]))
    );
    let marked = fs::read_to_string(b.root.join(file)).unwrap();
    for part in ["left version", "right version", "<<<<<<<", ">>>>>>>"] {
        assert_eq!(marked.matches(part).count(), 1);
    }
    let original = Offered::open(&first, 193, false);
    assert_eq!(original.head, current);
    original.published_file(&first, file, b"left version\n");
    println!("CHECK conflict installed markers and did not change the Branch");
    let resolved = b"reviewed resolution\n";
    fs::write(b.root.join(file), resolved).unwrap();
    let done = first.install(
        &b.writers(&[file]),
        &["commit", &b.ws, "--message", "resolved"],
        None,
    );
    assert_eq!(done.get_text("outcome"), Some("committed"));
    assert_eq!(done.get_text("parent"), Some(current.as_str()));
    b.head = done.get_text("commit").unwrap().to_owned();
    b.status(&first);
    b.check(file, Some(resolved));
    a.check(file, Some(b"left version\n"));
    let after = Offered::open(&first, 194, false);
    assert_eq!(after.head, b.head);
    after.published_file(&first, file, resolved);
    println!("CHECK explicit resolution on the same mount published exactly the chosen bytes");
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| b.drain(&first, file));
        a.drain(&first, file);
        peer.join().unwrap();
    });
    a.end(&first);
    b.end(&first);
    first.process.terminate();
}

use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{
    CommitControl, DaemonPhase, HelloRequest, Reply, Request, WindowsCommit, WorkspaceToken,
};
use layerfs_protocol::{duplex, sdk::unhex};
use layerfs_sandbox::{internal::Control, WorkspaceApi};
use std::time::{Duration, Instant};

impl Offered {
    pub(in super::super) fn control(&self) -> (Control, WorkspaceToken) {
        let bytes = |key: &str| -> [u8; 32] {
            unhex(self.receipt.get_text(key).unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        };
        let token = WorkspaceToken {
            workspace: WorkspaceId::from_authority(bytes("workspace")).unwrap(),
            namespace: self.receipt.get_int("namespace").unwrap(),
        };
        let port = u16::try_from(self.receipt.get_int("port").unwrap()).unwrap();
        let addr = (Ipv4Addr::LOCALHOST, port).into();
        let wait = Duration::from_secs(9);
        let stream = std::net::TcpStream::connect_timeout(&addr, wait).unwrap();
        stream.set_read_timeout(Some(wait)).unwrap();
        stream.set_write_timeout(Some(wait)).unwrap();
        let mut control =
            Control::new(duplex::initiate(stream, &bytes("client"), bytes("server")).unwrap());
        let instance = bytes("instance");
        assert!(
            matches!(control.call(Request::Hello(HelloRequest { expected_instance: Some(instance), wait_for_store:false })),
            Ok(Reply::Hello(status)) if status.instance==instance && status.phase==DaemonPhase::ControlReady)
        );
        (control, token)
    }
}

#[test]
#[ignore = "needs Windows Client for NFS, three free slots and isolated test Store"]
fn lost_live_reply_stays_unknown() {
    let (_store, _temp, mut first) = session("disconnect");
    let mut a = Offered::open(&first, 195, true);
    let mut b = Offered::open(&first, 196, true);
    a.write("left.bin", b"left");
    b.write("right.bin", b"right");
    let first_head = a.online(&first, &["left.bin"], "first");
    let (mut channel, token) = b.control();
    let request = WindowsCommit {
        attempt: Some(layerfs_history::CommitAttempt::from_bytes([0x5a; 16])),
        control: CommitControl {
            token,
            force: false,
            expected: None,
            message: Some("one attempt".into()),
            caller: None,
        },
        mount: b.receipt.get_text("mount").unwrap().parse().unwrap(),
        files: vec!["right.bin".into()],
    };
    let stop = channel.close_handle().unwrap();
    let status = || first.run(&b.receipt, &["status", &b.ws], None);
    std::thread::scope(|scope| {
        let sending = scope.spawn(|| WorkspaceApi::from_control(&mut channel).commit_unc(request));
        // Wait for admission, with no second send. This one's replacement
        // must still be waiting for the Windows client when we disconnect.
        let start = Instant::now();
        loop {
            let answer = status();
            if answer.get_text("activity") == Some("Committing") {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5) && !sending.is_finished());
            std::thread::sleep(Duration::from_millis(60));
        }
        stop.close().unwrap();
        let error = sending.join().unwrap().unwrap_err();
        assert!(error.attempted());
        let why = layerfs_sandbox::route::daemon::refusal::failure(error);
        assert_eq!(why.code, "Unavailable");
        assert_eq!(why.detail.get_text("outcome"), Some("unknown"));
        assert_eq!(why.detail.get("retryable"), Some(&SdkValue::Bool(false)));
        println!("CHECK original SDK lost its single Commit answer, outcome unknown");
    });
    assert!(channel.is_failed());
    a.check("left.bin", Some(b"left"));
    first.run(&b.receipt, &["unmount", &b.ws], Some("Busy"));
    assert_eq!(status().get_text("activity"), Some("Committing"));
    let limit = Instant::now() + Duration::from_secs(29);
    let current = loop {
        let observed = status();
        match observed.get_text("activity") {
            Some("Attaching") => break observed.get_text("commit").unwrap().to_owned(),
            Some("Committing") => (),
            _ => panic!("lost Commit custody not settled"),
        }
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(240));
    };
    assert_ne!(first_head, current);
    assert_ne!(current, b.head);
    b.head = current;
    let snapshot = Offered::open(&first, 197, false);
    assert_eq!(snapshot.head, b.head);
    snapshot.published_file(&first, "right.bin", b"right");
    b.check("left.bin", Some(b"left"));
    b.check("right.bin", Some(b"right"));
    println!(
        "CHECK later observation verified publication, no second Commit, peer stayed readable"
    );
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| b.drain(&first, "right.bin"));
        a.drain(&first, "left.bin");
        peer.join().unwrap();
    });
    a.end(&first);
    b.end(&first);
    first.process.terminate();
}

#[test]
#[ignore = "needs Windows Client for NFS, two free slots and isolated test Store"]
fn explicit_discard_only_after_close() {
    use layerfs_protocol::daemon::{Activity, CommitKnowledge, ControlCode};
    use layerfs_sandbox::route::daemon::workspace::Unmounted;
    let (_store, _temp, mut first) = session("discard");
    let view = Offered::open(&first, 198, true);
    let file = "discard-me.bin";
    view.write(file, b"private");
    let (mut control, token) = view.control();
    let mut api = WorkspaceApi::from_control(&mut control);
    let problem = api.revoke_for_unmount(token).unwrap_err();
    assert_eq!(
        layerfs_sandbox::route::daemon::refusal::failure(problem).code,
        "Busy"
    );
    view.check(file, Some(b"private"));
    println!("CHECK live discard refused and view remains readable");
    first.run(&view.receipt, &["unmount", &view.ws], Some("Dirty"));
    view.drain(&first, file);
    let refused = api.release_unattached(token).unwrap_err();
    assert!(matches!(
        refused.cause,
        layerfs_sandbox::OperationCause::Remote(ref why)
            if why.code == ControlCode::Busy && why.phase == "windows:dirty"
    ));
    let ticket = api.revoke_for_unmount(token).unwrap();
    assert_ne!(ticket, 0);
    // The wire route hands Close to the owner. Require the exact receipt
    // and prove completion separately, without submitting a second detach.
    assert_eq!(
        api.detach_revoked(token, ticket).unwrap(),
        Unmounted::Pending(CommitKnowledge::Absent)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match control.call(Request::Status(token)).unwrap() {
            Reply::Status(state) => {
                assert_eq!(state.token, token);
                assert_eq!(state.activity, Activity::Closing);
                assert!(state.published.is_none());
            }
            Reply::Refused(r)
                if r.code == ControlCode::Busy && r.detail == "Workspace cleanup pending" => {}
            Reply::Refused(r) => {
                assert_eq!(r.code, ControlCode::Failed);
                assert_eq!(r.phase, "owner submission");
                assert!(r.detail.contains("overlay deletion platform"), "{r:?}");
                assert!(r.published.is_none());
                break;
            }
            other => panic!("unexpected retirement observation {other:?}"),
        }
        assert!(Instant::now() < deadline, "logical Close did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        control.call(Request::Locate(token.workspace)),
        Ok(Reply::Refused(r)) if r.code == ControlCode::Missing
    ));
    println!("CHECK pending discard without publication then closed binding");
    assert!(matches!(
        control.call(Request::EndSession),
        Ok(Reply::SessionEnded)
    ));
    assert!(view.backing(&first).is_file());
    println!("CHECK SDK NOT_CLEANED overlay after explicit discard");
    let snapshot = Offered::open(&first, 199, false);
    assert_eq!(snapshot.head, view.head);
    snapshot.wire_only(&first, file);
    println!("CHECK explicit discard preserved Branch and left backing in custody");
    first.process.terminate();
}

#[test]
#[ignore = "needs Windows Client for NFS, two free slots and isolated test Store"]
fn ordinary_unmount_discards_only_the_confirmed_generation() {
    let (_store, _temp, mut first) = session("terminal");
    let view = Offered::open(&first, 200, true);
    let file = "unpublished.bin";
    view.check(file, None);
    first.run(&view.receipt, &["unmount", &view.ws], Some("Busy"));
    view.write(file, b"unsaved");
    first.run(&view.receipt, &["unmount", &view.ws], Some("Dirty"));
    view.check(file, Some(b"unsaved"));
    let wrong = with_field(
        view.receipt.clone(),
        "mount",
        SdkValue::text(u64::MAX.to_string()),
    );
    first.run(
        &wrong,
        &["unmount", &view.ws, "--confirm-unc-closed"],
        Some("InvalidInput"),
    );
    view.drain(&first, file);
    first.run(&wrong, &["unmount", &view.ws], Some("InvalidInput"));
    first.run(&view.receipt, &["status", &view.ws], None);
    view.end(&first);
    let snapshot = Offered::open(&first, 201, false);
    assert_eq!(snapshot.head, view.head);
    snapshot.wire_only(&first, file);
    println!("CHECK live Busy and Dirty retained, stale confirmation and unmount refused, terminal edits absent");
    first.process.terminate();
}
