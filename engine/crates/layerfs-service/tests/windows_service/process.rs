//! Exercise the installed protocol with the real Windows service executable.
//! Each generation has its own setup, authentication keys and overlay folder.
use super::{
    fixture::{getport, launch, Process},
    postgres_setup, seed, Client,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_persistence::PostgresSelection;
use layerfs_protocol::{
    daemon::{
        Activity, Answer, Call, CommitControl, ControlCode, DaemonPhase, HelloRequest, MountPhase,
        Reply, Request, WindowsNfsControl, WindowsNfsEndpoint, WindowsNfsReply, WindowsNfsStep,
        WorkspaceToken,
    },
    duplex::Connection,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(8);

// A Windows test package may run on a different host from Cargo. Its
// runner verifies both binaries before selecting the transferred daemon.
// An invalid explicit selection fails before any process is started.
pub(super) fn test_daemon() -> PathBuf {
    let path = std::env::var_os("LAYERFS_TEST_DAEMON")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_layerfs-service")));
    super::fixture::check_service(&path);
    path
}

struct Running {
    process: Process,
    connection: Connection,
    sequence: u64,
}

impl Running {
    fn launch(url: &str, schema: &str, dir: &Path) -> Self {
        let (process, connection) = launch(&test_daemon(), url, schema, dir);
        Self::hello(process, connection)
    }
    fn pair(url: &str, schema: &str, dir: &Path) -> (Self, Connection) {
        let (process, connections) =
            super::fixture::launch_connections(&test_daemon(), url, schema, dir, (501, 20));
        Self::hello_pair(process, connections)
    }

    fn hello_pair(
        process: Process,
        [connection, mut second]: [Connection; 2],
    ) -> (Self, Connection) {
        // Satisfy both first-record deadlines before doing any Store work.
        let first_call = Call {
            id: 1,
            request: Request::Hello(HelloRequest {
                expected_instance: None,
                wait_for_store: false,
            }),
        };
        second.send.send(&first_call.encode().unwrap()).unwrap();
        let app = Running::hello(process, connection);
        let hello = Answer::decode(second.receive.receive().unwrap()).unwrap();
        assert_eq!(hello.id, first_call.id);
        assert!(matches!(hello.reply, Reply::Hello(r) if r.phase == DaemonPhase::ControlReady));
        (app, second)
    }

    fn hello(process: Process, connection: Connection) -> Self {
        let mut running = Self {
            process,
            connection,
            sequence: 0,
        };
        let status = running.call(Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }));
        let Reply::Hello(state) = status else {
            panic!("expected a daemon Hello")
        };
        assert_eq!(state.phase, DaemonPhase::ControlReady);
        super::check_build(&test_daemon(), &state.build);
        running
    }

    fn call(&mut self, request: Request) -> Reply {
        self.sequence += 1;
        let call = Call {
            id: self.sequence,
            request,
        };
        self.connection.send.send(&call.encode().unwrap()).unwrap();
        let answer = Answer::decode(self.connection.receive.receive().unwrap()).unwrap();
        assert_eq!(answer.id, call.id);
        answer.reply
    }

    fn bind(&mut self, branch: BranchId, tag: u8) -> WorkspaceToken {
        let workspace = WorkspaceId::from_authority([tag; 32]).unwrap();
        let Reply::Bound { token, .. } = self.call(Request::Mount { workspace, branch }) else {
            panic!("expected Workspace binding")
        };
        assert_eq!(workspace, token.workspace);
        token
    }

    fn export(&mut self, token: WorkspaceToken, read_only: bool) -> (u64, Client, Vec<u8>) {
        let step = if read_only {
            WindowsNfsStep::ReadOnly
        } else {
            WindowsNfsStep::ReadWrite
        };
        let Reply::WindowsNfs(reply) = self.call(direct(token, step)) else {
            panic!("expected private endpoint")
        };
        assert_eq!(reply.token, token);
        let endpoint = reply.endpoint.unwrap();
        assert_eq!(endpoint.read_only, read_only);
        assert!(endpoint.letter.is_none());
        let mut client = Client::connect(([127, 0, 0, 1], endpoint.port).into(), 501, 20);
        let root = client.mnt(&endpoint.path);
        (reply.mount, client, root)
    }

    fn finish(&mut self, token: WorkspaceToken, mount: u64) {
        let result = self.call(direct(token, WindowsNfsStep::Finish(mount)));
        assert!(
            matches!(result,Reply::WindowsNfs(r) if r.token==token &&r.mount==mount && r.endpoint.is_none())
        );
    }

    fn close(&mut self, token: WorkspaceToken, dir: &Path) {
        let result = self.call(Request::ReleaseUnattached(token));
        assert!(matches!(result,Reply::Unmounted(t)if t==token));
        assert!(matches!(
            self.call(Request::Locate(token.workspace)),
            Reply::Refused(r) if r.code == ControlCode::Missing
        ));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.call(Request::Status(token)) {
                Reply::Refused(r)
                    if r.code == ControlCode::Busy
                        && r.detail == "Workspace cleanup pending"
                        && Instant::now() < deadline =>
                {
                    std::thread::yield_now()
                }
                Reply::Refused(r) => {
                    assert_eq!(r.code, ControlCode::Failed);
                    assert_eq!(r.phase, "owner submission");
                    let retained = dir.join(format!("{}.sqlite", token.namespace));
                    assert!(retained.is_file());
                    println!("NOT_CLEANED {}", retained.display());
                    break;
                }
                _ => panic!("expected retained Windows overlay"),
            }
        }
    }
}

fn direct(token: WorkspaceToken, step: WindowsNfsStep) -> Request {
    Request::WindowsNfs(WindowsNfsControl { token, step })
}

fn publish(token: WorkspaceToken) -> Request {
    Request::Commit(CommitControl {
        token,
        force: false,
        message: Some("Windows process test".into()),
        caller: None,
        expected: None,
    })
}

#[test]
fn private_control_validates_frames_and_redacts_the_export() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([12; 32]).unwrap(),
        namespace: 1,
    };
    let request = Call {
        id: 3,
        request: direct(token, WindowsNfsStep::Finish(2)),
    };
    for letter in [0, b'C', b'[', b'y', 255] {
        assert!(Call {
            id: 1,
            request: direct(token, discover(letter, false))
        }
        .encode()
        .is_err());
        assert!(WindowsNfsEndpoint::host(Some(letter)).is_err());
    }
    for step in [
        WindowsNfsStep::Unc { read_only: true },
        WindowsNfsStep::Unc { read_only: false },
        WindowsNfsStep::ClosedUnc(4),
        WindowsNfsStep::ObserveUnc(4),
        WindowsNfsStep::ForRename(4),
        discover(b'D', false),
        discover(b'Z', true),
        WindowsNfsStep::Detached {
            letter: b'Z',
            mount: 2,
        },
    ] {
        let mut data = Call {
            id: 1,
            request: direct(token, step),
        }
        .encode()
        .unwrap();
        assert!(
            matches!(Call::decode(&data).unwrap().request,Request::WindowsNfs(c) if c.step==step)
        );
        data.pop();
        assert!(Call::decode(&data).is_err());
    }
    let mut encoded = request.encode().unwrap();
    // The Windows controller and service must upgrade together. Neither
    // previous attachment tag may be confused with a shared operation.
    const TAG: usize = 5 + 8; // magic and call id
    assert_eq!(encoded[TAG], 0xe0);
    let mut old = encoded.clone();
    old[TAG] = 26;
    assert!(Call::decode(&old).is_err());
    assert!(
        matches!(Call::decode(&encoded).unwrap().request,Request::WindowsNfs(c) if c.step==WindowsNfsStep::Finish(2)&& c.token==token)
    );
    encoded.push(0);
    assert!(Call::decode(&encoded).is_err());
    assert!(Call {
        id: 4,
        request: direct(token, WindowsNfsStep::Finish(0))
    }
    .encode()
    .is_err());
    let answer = |port: u16, path: &str| Answer {
        id: 2,
        reply: Reply::WindowsNfs(WindowsNfsReply {
            token,
            mount: 2,
            cleaned: false,
            unmount_replies: None,
            endpoint: Some(WindowsNfsEndpoint {
                unc: false,
                port,
                letter: None,
                path: path.to_owned(),
                read_only: true,
            }),
        }),
    };
    let name = format!("/{}", "a".repeat(32));
    let valid = answer(2000, &name);
    assert!(!format!("{valid:?}").contains(&name));
    let bytes = valid.encode().unwrap();
    assert_eq!(bytes[TAG], 0xe0);
    let mut old = bytes.clone();
    old[TAG] = 25;
    assert!(Answer::decode(&old).is_err());
    assert!(
        matches!(Answer::decode(&bytes).unwrap().reply,Reply::WindowsNfs(r)if r.endpoint.as_ref().is_some_and(|e|e.path==name))
    );
    assert!(Answer::decode(&bytes[..bytes.len() - 1]).is_err());
    assert!(answer(0, &name).encode().is_err());
    for path in [
        "/",
        "/wrong",
        &name.to_ascii_uppercase(),
        &format!("{name}/"),
    ] {
        assert!(answer(2000, path).encode().is_err());
    }
}

#[test]
fn windows_commit_records_require_the_exact_export_and_redact_names() {
    use layerfs_protocol::daemon::WindowsCommit;
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([72; 32]).unwrap(),
        namespace: 3,
    };
    let Request::Commit(control) = publish(token) else {
        unreachable!()
    };
    let live = WindowsCommit {
        attempt: None,
        control,
        mount: 27,
        files: vec!["private-stage/first".into(), "private-other".into()],
    };
    let call = |request| Call {
        id: 3,
        request: Request::WindowsCommit(Box::new(request)),
    };
    let valid = call(live.clone());
    assert!(!format!("{valid:?}").contains("private-"));
    let mut record = valid.encode().unwrap();
    assert_eq!(record[13], 0xe1);
    assert_eq!(Call::decode(&record).unwrap().request, valid.request);
    assert!(Call::decode(&record[..record.len() - 1]).is_err());
    record.push(0);
    assert!(Call::decode(&record).is_err());
    let tagged = call(WindowsCommit {
        attempt: Some(layerfs_history::CommitAttempt::from_bytes([23; 16])),
        ..live.clone()
    });
    let mut encoded = tagged.encode().unwrap();
    assert_eq!(encoded[13], 0xe2);
    assert_eq!(&encoded[14..30], &[23; 16]);
    assert_eq!(Call::decode(&encoded).unwrap().request, tagged.request);
    assert!(Call::decode(&encoded[..29]).is_err());
    assert!(Call::decode(&encoded[..encoded.len() - 1]).is_err());
    encoded.push(0);
    assert!(Call::decode(&encoded).is_err());
    for files in [vec![], vec![String::new()], vec!["a".repeat(65536)]] {
        assert!(call(WindowsCommit {
            files,
            ..live.clone()
        })
        .encode()
        .is_err());
    }
    assert!(call(WindowsCommit {
        mount: 0,
        ..live.clone()
    })
    .encode()
    .is_err());
    let mut forced = live;
    forced.control.force = true;
    assert!(call(forced).encode().is_err());
}

#[test]
fn case_aliases_of_the_overlay_are_not_separate_mount_homes() {
    use layerfs_daemon::application::windows::serve;
    let name = format!("LayerFs-Alias-{}", std::process::id());
    let dir = std::env::temp_dir().join(&name);
    fs::create_dir(&dir).unwrap();
    // A non-empty fixture also stops the old code before opening a Store.
    let file = dir.join("sentinel");
    fs::write(&file, b"keep").unwrap();
    let mut config = postgres_setup("host=127.0.0.1 dbname=test", "unused", &dir);
    let alias = dir.with_file_name(name.to_lowercase());
    for home in [
        &alias,
        &alias.join("child"),
        &alias.join("child").join("deep"),
    ] {
        config.mounts = home.to_str().unwrap().to_owned();
        let error = serve(&config.encode().unwrap(), |_| panic!("ready")).unwrap_err();
        assert_eq!(error, "separate local overlay directory");
    }
    assert_eq!(fs::read(&file).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    fs::remove_file(file).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn foreground_rejects_non_loopback_before_acquiring_directories() {
    let dir = std::env::temp_dir().join(format!("win-nfs-{}-reject", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut config = postgres_setup("host=127.0.0.1 dbname=test", "unused", &dir);
    config.listen = "0.0.0.0:0".into();
    let mut child = Process::start(&test_daemon());
    child.input(&config.encode().unwrap());
    let deadline = Instant::now() + WAIT;
    let exit = loop {
        if let Some(code) = child.0.try_wait().unwrap() {
            break code;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(exit.code(), Some(1));
    assert!(fs::read_dir(&dir).unwrap().next().is_none());
    assert!(!Path::new(&config.mounts).exists());
}

#[test]
#[ignore = "needs a private PostgreSQL database"]
fn foreground_commits_and_recovers_after_losing_an_active_export() {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_daemon_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-daemon"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let (mut app, mut second) = Running::pair(&url, &schema, &first);
    let x = app.bind(branch, 61);
    let mut refuse = |id, writeback: bool| {
        let request = Request::AttachWith {
            token: x,
            writeback,
            name: None,
            target: None,
            allow_other: !writeback,
        };
        second
            .send
            .send(&Call { id, request }.encode().unwrap())
            .unwrap();
        let reply = Answer::decode(second.receive.receive().unwrap()).unwrap();
        assert_eq!(reply.id, id);
        reply.reply
    };
    let y = app.bind(branch, 62);
    let (id, mut writer, root) = app.export(x, false);
    let (peer_id, mut peer, old) = app.export(y, true);
    let folder = writer.mkdir(&root, b"stage", 0o755).unwrap().handle;
    let file = writer.touch(&folder, b"marker", 0o644).unwrap().handle;
    writer.write_all(&file, 0, b"published", 9);
    writer.commit(&file).unwrap();
    writer.rename(&root, b"stage", &root, b"saved").unwrap();
    writer.mkdir(&root, b"gone", 0o755).unwrap();
    writer.rmdir(&root, b"gone").unwrap();
    assert_eq!(peer.lookup(&old, b"saved").unwrap_err(), 2);
    assert!(matches!(peer.touch(&old, b"blocked", 0o644), Err(30)));
    assert!(matches!(app.call(publish(x)),Reply::Refused(r) if r.code==ControlCode::Busy));
    assert!(
        matches!(app.call(direct(x,WindowsNfsStep::Finish(id+1))),Reply::Refused(r) if r.code==ControlCode::Invalid)
    );
    let Reply::Status(s) = app.call(Request::Status(x)) else {
        panic!("missing attachment status")
    };
    assert_eq!(s.activity, Activity::Attaching);
    let kernel = s.kernel.unwrap();
    assert_eq!(kernel.phase, MountPhase::Attaching);
    assert!(kernel.ready.is_none());
    // A second controller must neither take an active export nor discard
    // the dirty, idle binding after Finish. Commit the original bytes below.
    assert!(matches!(refuse(2, true), Reply::Refused(r) if r.code == ControlCode::Busy));
    drop(writer);
    app.finish(x, id);
    for (sequence, writeback) in [(3, false), (4, true)] {
        let Reply::SdkRefused(reason) = refuse(sequence, writeback) else {
            panic!("expected a profile refusal")
        };
        assert_eq!(reason.code, "Unsupported");
        assert_eq!(
            reason.detail.get("released"),
            Some(&layerfs_protocol::sdk::SdkValue::Bool(false))
        );
    }
    drop(second);
    println!("CHECK two controls retained dirty edits after refused Attach");
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(x))
    else {
        panic!("missing Commit")
    };
    println!("daemon Commit {:?}", record.id);
    assert_eq!(peer.lookup(&old, b"saved").unwrap_err(), 2);
    drop(peer);
    app.finish(y, peer_id);
    app.close(y, &first);
    app.close(x, &first);

    let dirty = app.bind(branch, 63);
    let (_, mut transient, root) = app.export(dirty, false);
    let saved = transient.lookup(&root, b"saved").unwrap().0;
    let marker = transient.lookup(&saved, b"marker").unwrap().0;
    assert_eq!(transient.read_all(&marker, 32), b"published");
    transient.write_all(&marker, 0, b"unsettled", 9);
    transient.commit(&marker).unwrap();
    assert_eq!(transient.read_all(&marker, 32), b"unsettled");
    app.process.terminate();
    drop(transient);
    drop(app);
    let old_overlay = first.join(format!("{}.sqlite", dirty.namespace));
    let old_bytes = fs::read(&old_overlay).unwrap();
    println!("NOT_CLEANED {}", old_overlay.display());

    let second = home.join("second");
    let mut fresh = Running::launch(&url, &schema, &second);
    let reader = fresh.bind(branch, 64);
    let Reply::Status(status) = fresh.call(Request::Status(reader)) else {
        panic!("missing recovered binding")
    };
    assert_eq!(status.binding.branch.head_commit, Some(record.id));
    let (epoch, mut client, root) = fresh.export(reader, true);
    let saved = client.lookup(&root, b"saved").unwrap().0;
    let marker = client.lookup(&saved, b"marker").unwrap().0;
    assert_eq!(client.read_all(&marker, 32), b"published");
    for name in [b"stage".as_slice(), b"gone"] {
        assert_eq!(client.lookup(&root, name).unwrap_err(), 2);
    }
    drop(client);
    fresh.finish(reader, epoch);
    fresh.close(reader, &second);
    assert!(fs::read(&old_overlay).unwrap() == old_bytes);
    assert!(!home.join("unused-mounts").exists());
    fresh.process.terminate();
}

fn discover(letter: u8, read_only: bool) -> WindowsNfsStep {
    WindowsNfsStep::Discover { letter, read_only }
}

fn release_wire(mut client: Client, path: &str) {
    let mut arg = layerfs_nfs::protocol::xdr::Writer::new();
    arg.opaque(path.as_bytes());
    assert_eq!(
        client.call(super::client::MOUNT, 3, arg.as_bytes()),
        (0, Vec::new())
    );
}

// This test controller simulates the detach acknowledgement after UMNT. It
// cannot attest the operating system's redirector, cache or drive letters.
#[test]
#[ignore = "requires a private PostgreSQL database and free loopback TCP/UDP 111"]
fn two_discovery_slots_separate_mounts_and_release_both_transports() {
    use std::net::{TcpListener, UdpSocket};
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_slots_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-slots"));
    fs::create_dir(&home).unwrap();
    let dir = home.join("discovery");
    let (mut app, observer) = Running::pair(&url, &schema, &dir);
    let primary = WindowsNfsEndpoint::host(Some(b'Z')).unwrap();
    let secondary = WindowsNfsEndpoint::host(Some(b'Y')).unwrap();
    assert_eq!(primary.octets(), [127, 0, 0, 1]);
    assert_eq!(secondary.octets(), [127, 0, 0, 2]);
    let occupied = TcpListener::bind((primary, 111)).unwrap();
    let blocked = app.bind(branch, 70);
    let failure = app.call(direct(blocked, discover(b'Z', false)));
    assert!(
        matches!(failure,Reply::Refused(r) if r.code==ControlCode::Failed &&r.phase=="attach:portmapper")
    );
    assert_eq!(occupied.local_addr().unwrap().port(), 111);
    app.close(blocked, &dir);
    drop(occupied);

    let x = app.bind(branch, 71);
    let y = app.bind(branch, 72);
    // Close immediately after the first successful MNT, with no further
    // request or delay between the reply and this controller's message.
    let Reply::WindowsNfs(early) = app.call(direct(x, discover(b'Z', true))) else {
        panic!("missing early drive endpoint")
    };
    let early_ep = early.endpoint.unwrap();
    let mut short = Client::connect((primary, early_ep.port).into(), 501, 20);
    assert!(!short.mnt(&early_ep.path).is_empty());
    drop(short);
    assert!(matches!(
        app.call(direct(x,WindowsNfsStep::Detached{letter:b'Z',mount:early.mount})),
        Reply::WindowsNfs(v) if v.mount==early.mount && v.endpoint.is_none()
    ));
    let Reply::WindowsNfs(a) = app.call(direct(x, discover(b'Z', false))) else {
        panic!("missing first endpoint")
    };
    let Reply::WindowsNfs(b) = app.call(direct(y, discover(b'Y', true))) else {
        panic!("missing second endpoint")
    };
    let (left, right) = (a.endpoint.unwrap(), b.endpoint.unwrap());
    assert_eq!(left.letter, Some(b'Z'));
    assert_eq!(right.letter, Some(b'Y'));
    assert!(!left.read_only && right.read_only);
    assert!(left.path != right.path);
    for (address, endpoint) in [(primary, &left), (secondary, &right)] {
        for program in [super::client::MOUNT, super::client::NFS] {
            for tcp in [false, true] {
                assert_eq!(getport(address, program, tcp), endpoint.port);
            }
        }
    }
    let finish = |token, mount, letter| direct(token, WindowsNfsStep::Detached { letter, mount });
    assert!(
        matches!(app.call(finish(x,a.mount,b'Z')),Reply::Refused(r)if r.code==ControlCode::Invalid)
    );
    let mut writer = Client::connect((primary, left.port).into(), 501, 20);
    let mut peer = Client::connect((secondary, right.port).into(), 501, 20);
    assert_eq!(writer.try_mnt(&right.path), Err(2));
    let root = writer.mnt(&left.path);
    let old = peer.mnt(&right.path);
    let file = writer.touch(&root, b"shared", 0o644).unwrap().handle;
    writer.write_all(&file, 0, b"slot", 4);
    writer.commit(&file).unwrap();
    assert_eq!(peer.lookup(&old, b"shared").unwrap_err(), 2);
    assert!(matches!(peer.touch(&old, b"blocked", 0o644), Err(30)));
    assert!(matches!(app.call(publish(x)),Reply::Refused(r) if r.code==ControlCode::Busy));
    assert!(
        matches!(app.call(direct(x,WindowsNfsStep::Finish(a.mount))),Reply::Refused(r) if r.code==ControlCode::Invalid)
    );
    assert!(
        matches!(app.call(finish(x,a.mount,b'Y')),Reply::Refused(r) if r.code==ControlCode::Invalid)
    );
    assert_eq!(writer.read_all(&file, 64), b"slot");
    release_wire(writer, &left.path);
    assert!(
        matches!(app.call(finish(x,a.mount,b'Z')),Reply::WindowsNfs(v) if v.endpoint.is_none() &&v.mount==a.mount)
    );
    let _ztcp = TcpListener::bind((primary, 111)).unwrap();
    let _zudp = UdpSocket::bind((primary, 111)).unwrap();
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(x))
    else {
        panic!("commit after drain")
    };
    println!("dual portmap Commit {:?}", record.id);
    app.close(x, &dir);
    assert_eq!(getport(secondary, super::client::NFS, false), right.port);
    assert_eq!(peer.lookup(&old, b"shared").unwrap_err(), 2);
    release_wire(peer, &right.path);
    assert!(
        matches!(app.call(finish(y,b.mount,b'Y')),Reply::WindowsNfs(v) if v.endpoint.is_none() && v.mount==b.mount)
    );
    let _ytcp = TcpListener::bind((secondary, 111)).unwrap();
    let _yudp = UdpSocket::bind((secondary, 111)).unwrap();
    app.close(y, &dir);
    let reader = app.bind(branch, 73);
    let (epoch, mut client, root) = app.export(reader, true);
    let handle = client.lookup(&root, b"shared").unwrap().0;
    assert_eq!(client.read_all(&handle, 64), b"slot");
    drop(client);
    app.finish(reader, epoch);
    app.close(reader, &dir);
    drop((_ztcp, _zudp));
    interrupted_export(&mut app, observer, branch, &dir, Some(b'Z'));
    app.process.terminate();
}

#[test]
#[ignore = "private NTFS or PostgreSQL Store and loopback TCP and UDP 111"]
fn interrupted_unc_retains_binding_and_refuses_commit() {
    let (store, branch) = crate::test_store::seed("nfs_interrupt", "main");
    let dir = std::env::temp_dir().join(format!("win-nfs-{}-unc", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let slot = dir.join("interrupted");
    let (process, connections) =
        super::fixture::launch_store(&test_daemon(), store, &slot, (501, 20));
    let (mut app, observer) = Running::hello_pair(process, connections);
    interrupted_export(&mut app, observer, branch, &slot, None);
    app.process.terminate();
    println!("CHECK interrupted UNC retained binding refused Commit unchanged head");
}

// The library can leave a refused seal open. The daemon has already
// withdrawn discovery. Losing a record there must retain the binding.
fn interrupted_export(
    app: &mut Running,
    observer: Connection,
    branch: BranchId,
    dir: &Path,
    letter: Option<u8>,
) {
    let token = app.bind(branch, 85);
    let Reply::Status(before) = app.call(Request::Status(token)) else {
        panic!("missing initial status")
    };
    let (offer, host) = match letter {
        Some(drive) => (
            discover(drive, false),
            WindowsNfsEndpoint::host(letter).unwrap(),
        ),
        None => (
            WindowsNfsStep::Unc { read_only: false },
            WindowsNfsEndpoint::unc_host(token),
        ),
    };
    let Reply::WindowsNfs(active) = app.call(direct(token, offer)) else {
        panic!("missing test export")
    };
    let endpoint = active.endpoint.unwrap();
    let mut client = Client::connect((host, endpoint.port).into(), 501, 20);
    let root = client.mnt(&endpoint.path);
    if letter.is_none() {
        assert!(matches!(
            app.call(Request::ReleaseUnattached(token)),
            Reply::Refused(r) if r.code == ControlCode::Busy
                && r.phase == "force:admission" && r.published.is_none()
        ));
    }
    let file = client.touch(&root, b"unconfirmed", 0o644).unwrap().handle;
    client.write_all(&file, 0, b"held", 4);
    if letter.is_none() {
        assert!(matches!(
            app.call(Request::ReleaseUnattached(token)),
            Reply::Refused(r) if r.code == ControlCode::Busy
                && r.phase == "windows:dirty" && r.published.is_none()
        ));
    }
    assert_eq!(client.read_all(&file, 16), b"held");
    client.interrupt_record();
    let close = match letter {
        Some(letter) => WindowsNfsStep::Detached {
            letter,
            mount: active.mount,
        },
        None => WindowsNfsStep::ClosedUnc(active.mount),
    };
    assert!(matches!(
        app.call(direct(token, close)),
        Reply::Refused(r) if r.code == ControlCode::Unknown
            && r.phase == "windows:detach" && r.published.is_none()
    ));
    // Unknown ends the original control connection. Use the independent
    // authenticated observer. Never send a second close.
    app.connection = observer;
    app.sequence = 1;
    let Reply::Status(after) = app.call(Request::Status(token)) else {
        panic!("missing retained status")
    };
    assert_eq!(after.activity, Activity::Uncertain);
    assert_eq!(after.token, token);
    let held = after.kernel.unwrap();
    assert_eq!(held.phase, MountPhase::Attaching);
    assert!(!held.detached && held.ready.is_none());
    assert!(after
        .broken
        .as_deref()
        .unwrap()
        .contains("Windows NFS client"));
    assert!(matches!(app.call(publish(token)),
        Reply::Refused(r) if r.code == ControlCode::Unknown
            && r.phase == "windows:detach" && r.published.is_none()));
    assert!(after.published.is_none());
    assert_eq!(
        before.binding.branch.head_commit,
        after.binding.branch.head_commit
    );
    let retained = dir.join(format!("{}.sqlite", token.namespace));
    assert!(retained.is_file());
    println!("NOT_CLEANED interrupted export {}", retained.display());
}

#[test]
#[ignore = "needs private PostgreSQL and loopback TCP and UDP 111"]
fn unc_endpoint_ends_only_after_exact_ack_and_preserves_mode_after_commit() {
    use std::net::{TcpListener, UdpSocket};
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_unc_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-unc"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = Running::launch(&url, &schema, &first);
    let token = app.bind(branch, 81);
    let open = |token, read_only| direct(token, WindowsNfsStep::Unc { read_only });
    let close = |token, id| direct(token, WindowsNfsStep::ClosedUnc(id));
    let Reply::WindowsNfs(early) = app.call(open(token, true)) else {
        panic!("missing early UNC endpoint")
    };
    let early_ep = early.endpoint.unwrap();
    let mut short = Client::connect(
        (WindowsNfsEndpoint::unc_host(token), early_ep.port).into(),
        501,
        20,
    );
    assert!(!short.mnt(&early_ep.path).is_empty());
    assert!(matches!(
        app.call(close(token,early.mount)),
        Reply::WindowsNfs(v) if v.mount==early.mount && v.endpoint.is_none()
    ));
    drop(short);
    let Reply::WindowsNfs(w) = app.call(open(token, false)) else {
        panic!("missing UNC response")
    };
    let observe = |id| direct(token, WindowsNfsStep::ObserveUnc(id));
    assert!(
        matches!(app.call(observe(w.mount+1)),Reply::Refused(r)if r.code==ControlCode::Invalid)
    );
    assert!(
        matches!(app.call(observe(w.mount)),Reply::WindowsNfs(r)if r.endpoint.is_none() && r.unmount_replies==Some(0))
    );
    let head = WindowsNfsEndpoint::unc_host(token);
    assert_eq!(head.octets(), [127, 0, 82, 82]);
    let path = w.unc_root().unwrap();
    assert!(matches!(
        app.call(direct(token, WindowsNfsStep::ForRename(w.mount))),
        Reply::WindowsNfs(reply) if reply == w
    ));
    let ep = w.endpoint.unwrap();
    assert!(ep.unc && !ep.read_only && ep.letter.is_none());
    let (public, private) = ep.path[1..].split_once('/').unwrap();
    assert!(public == "layerfs" && private.len() == 32);
    assert!(path == format!(r"\\{head}\{public}\{private}"));
    // A valid GETPORT from a client that closes without reading the
    // datagram must leave discovery available for the following clients.
    let leaving = UdpSocket::bind((head, 0)).unwrap();
    leaving.set_write_timeout(Some(WAIT)).unwrap();
    let mut query = layerfs_nfs::protocol::xdr::Writer::new();
    for word in [
        334,
        0,
        2,
        100_000,
        2,
        3,
        0,
        0,
        0,
        0,
        super::client::NFS,
        3,
        6,
        0,
    ] {
        query.u32(word);
    }
    assert_eq!(
        leaving.send_to(query.as_bytes(), (head, 111)).unwrap(),
        query.as_bytes().len()
    );
    drop(leaving);
    for program in [super::client::MOUNT, super::client::NFS] {
        for tcp in [true, false] {
            assert_eq!(getport(head, program, tcp), ep.port);
        }
    }
    assert!(
        matches!(app.call(close(token,w.mount)),Reply::Refused(r) if r.code==ControlCode::Invalid)
    );
    let mut writer = Client::connect((head, ep.port).into(), 501, 20);
    let outer = writer.mnt("/layerfs");
    assert!(matches!(
        writer.lookup(&outer, b"other"),
        Err(super::client::NOENT)
    ));
    assert!(
        matches!(app.call(close(token,w.mount)),Reply::Refused(r) if r.code==ControlCode::Invalid)
    );
    let admitted = writer.lookup(&outer, private.as_bytes()).unwrap().0;
    assert_ne!(admitted, outer);
    let root = writer.mnt(&ep.path);
    assert_eq!(admitted, root);
    let file = writer.touch(&root, b"data", 0o644).unwrap().handle;
    writer.write_all(&file, 0, b"from UNC", 8);
    writer.commit(&file).unwrap();
    for step in [
        WindowsNfsStep::Finish(w.mount),
        WindowsNfsStep::Detached {
            mount: w.mount,
            letter: b'Y',
        },
        WindowsNfsStep::ClosedUnc(w.mount + 1),
        WindowsNfsStep::ForRename(w.mount + 1),
    ] {
        assert!(
            matches!(app.call(direct(token,step)),Reply::Refused(r)if r.code==ControlCode::Invalid)
        );
    }
    assert!(matches!(app.call(publish(token)),Reply::Refused(r) if r.code==ControlCode::Busy));
    assert_eq!(writer.read_all(&file, 32), b"from UNC");
    let mut arg = layerfs_nfs::protocol::xdr::Writer::new();
    arg.opaque(ep.path.as_bytes());
    assert_eq!(
        writer.call(super::client::MOUNT, 3, arg.as_bytes()),
        (0, Vec::new())
    );
    assert_eq!(writer.call(super::client::MOUNT, 0, &[]), (0, Vec::new()));
    assert!(
        matches!(app.call(observe(w.mount)),Reply::WindowsNfs(r)if r.token==token && r.mount==w.mount && r.endpoint.is_none() && r.unmount_replies==Some(1))
    );
    assert!(matches!(app.call(publish(token)),Reply::Refused(r)if r.code==ControlCode::Busy));
    // A verified, idle redirector socket can outlive the writer.
    assert!(
        matches!(app.call(close(token,w.mount)),Reply::WindowsNfs(v) if v.token==token && v.mount==w.mount && v.endpoint.is_none())
    );
    drop(writer);
    assert!(matches!(app.call(observe(w.mount)),Reply::Refused(r)if r.code==ControlCode::Invalid));
    let _tcp = TcpListener::bind((head, 111)).unwrap();
    let _udp = UdpSocket::bind((head, 111)).unwrap();
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(token))
    else {
        panic!("missing UNC Commit")
    };
    app.close(token, &first);
    app.process.terminate();
    drop(app);
    let second = home.join("restart");
    let (mut app, observer) = Running::pair(&url, &schema, &second);
    let reader = app.bind(branch, 82);
    assert!(
        matches!(app.call(Request::Status(reader)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
    );
    let Reply::WindowsNfs(r) = app.call(open(reader, true)) else {
        panic!("missing reopened UNC")
    };
    assert!(r.unc_root().unwrap() != path);
    assert!(matches!(
        app.call(direct(reader, WindowsNfsStep::ForRename(r.mount))),
        Reply::Refused(reason) if reason.code == ControlCode::Invalid
    ));
    let ep = r.endpoint.unwrap();
    assert!(ep.unc && ep.read_only && ep.letter.is_none());
    let mut peer = Client::connect(
        (WindowsNfsEndpoint::unc_host(reader), ep.port).into(),
        501,
        20,
    );
    let root = peer.mnt(&ep.path);
    let file = peer.lookup(&root, b"data").unwrap().0;
    assert_eq!(peer.read_all(&file, 32), b"from UNC");
    assert_eq!(peer.getattr(&file).unwrap().mode, 0o444);
    assert!(matches!(peer.write(&file, 0, b"no"), Err(30)));
    assert!(
        matches!(app.call(close(reader,r.mount)),Reply::WindowsNfs(v) if v.token==reader && v.mount==r.mount && v.endpoint.is_none())
    );
    drop(peer);
    let (direct_id, mut wire, root) = app.export(reader, true);
    let file = wire.lookup(&root, b"data").unwrap().0;
    assert_eq!(wire.getattr(&file).unwrap().mode, 0o644);
    assert_eq!(wire.read_all(&file, 32), b"from UNC");
    drop(wire);
    app.finish(reader, direct_id);
    app.close(reader, &second);
    interrupted_export(&mut app, observer, branch, &second, None);
    app.process.terminate();
}

#[path = "recovery.rs"]
mod recovery;
#[path = "system.rs"]
mod system;

#[test]
#[ignore = "requires private NTFS or PostgreSQL Store"]
fn control_connection_outlives_handshake_while_the_nfs_client_is_active() {
    let (store, branch) = crate::test_store::seed("nfs_held", "main");
    let pid = std::process::id();
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-held"));
    fs::create_dir(&home).unwrap();
    let first = home.join("slot");
    let (process, [connection]) =
        super::fixture::launch_store(&test_daemon(), store, &first, (501, 20));
    let mut app = Running::hello(process, connection);
    let token = app.bind(branch, 101);
    let (id, mut client, root) = app.export(token, true);
    // Let the original handshake wait elapse with no request in flight,
    // no keepalive and no other connection competing for this slot.
    std::thread::sleep(Duration::from_millis(
        u64::from(super::fixture::HANDSHAKE_MS) + 500,
    ));
    assert!(client.getattr(&root).is_ok());
    assert!(
        matches!(app.call(Request::Status(token)),Reply::Status(s)if s.activity==Activity::Attaching)
    );
    drop(client);
    app.finish(token, id);
    app.close(token, &first);
    app.process.terminate();
    println!("CHECK same control connection after handshake wait with active NFS");
}
