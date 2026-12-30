//! Windows SDK admission and ownership on the existing authenticated channel.
#![cfg(windows)]
use layerfs_history::WorkspaceId;
use layerfs_os::process::wait_bounded;
use layerfs_protocol::{
    daemon::{
        Answer, Call, ControlCode, ControlRefusal, Reply, Request, WindowsNfsEndpoint,
        WindowsNfsReply, WindowsNfsStep as Step, WorkspaceToken,
    },
    duplex,
};
use layerfs_sandbox::{
    internal::{Control, ControlPhase},
    OperationCause, WorkspaceApi,
};
use std::{
    net::{TcpListener, TcpStream},
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(3);
const NAME: &str = "/1234567890abcdef1234567890abcdef";

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([7; 32]).unwrap(),
        namespace: 5,
    }
}
fn offer(letter: Option<u8>, read_only: bool) -> WindowsNfsReply {
    WindowsNfsReply {
        token: token(),
        mount: 6,
        cleaned: false,
        unmount_replies: None,
        endpoint: Some(WindowsNfsEndpoint {
            unc: false,
            port: 5731,
            letter,
            read_only,
            path: NAME.to_owned(),
        }),
    }
}
fn unc(read_only: bool) -> WindowsNfsReply {
    let mut result = offer(None, read_only);
    result.endpoint.as_mut().unwrap().unc = true;
    result
}

fn writable_child() -> WindowsNfsReply {
    let mut response = unc(false);
    response.endpoint.as_mut().unwrap().path =
        "/layerfs/abcdef0123456789abcdef0123456789".to_owned();
    response
}

fn observed(mount: u64, n: u64) -> WindowsNfsReply {
    WindowsNfsReply {
        unmount_replies: Some(n),
        ..closed(mount)
    }
}
fn closed(mount: u64) -> WindowsNfsReply {
    WindowsNfsReply {
        token: token(),
        mount,
        cleaned: false,
        unmount_replies: None,
        endpoint: None,
    }
}
fn cleaned(mount: u64) -> WindowsNfsReply {
    WindowsNfsReply {
        cleaned: true,
        ..closed(mount)
    }
}
fn discovery() -> Step {
    Step::Discover {
        letter: b'Y',
        read_only: false,
    }
}

fn channel(
    step: Step,
    reply: Option<Reply>,
    wrong_id: bool,
) -> (Control, std::thread::JoinHandle<()>) {
    exchange(
        Request::WindowsNfs(layerfs_protocol::daemon::WindowsNfsControl {
            token: token(),
            step,
        }),
        reply,
        wrong_id,
    )
}

fn exchange(
    expected: Request,
    reply: Option<Reply>,
    wrong_id: bool,
) -> (Control, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    let stream = TcpStream::connect_timeout(&listener.local_addr().unwrap(), WAIT).unwrap();
    listener.set_nonblocking(true).unwrap();
    // Winsock can finish the connect before the listener reports a queued peer.
    let (peer, address) = wait_bounded(deadline, Duration::from_millis(1), || {
        match listener.accept() {
            Ok(pair) => Ok(Some(pair)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    })
    .unwrap()
    .expect("loopback peer was not ready by the connection deadline");
    assert_eq!(address, stream.local_addr().unwrap());
    peer.set_nonblocking(false).unwrap();
    for s in [&peer, &stream] {
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
    }
    let daemon = duplex::generate_keypair().unwrap();
    let client = duplex::generate_keypair().unwrap();
    let server = std::thread::spawn(move || {
        let mut link = duplex::accept(peer, &daemon.private, client.public).unwrap();
        let call = Call::decode(link.receive.receive().unwrap()).unwrap();
        assert_eq!(call.id, 1);
        assert_eq!(call.request, expected);
        if let Some(reply) = reply {
            link.send
                .send(
                    &Answer {
                        id: if wrong_id { 2 } else { 1 },
                        reply,
                    }
                    .encode()
                    .unwrap(),
                )
                .unwrap();
            assert!(
                link.receive.receive().is_err(),
                "a second operation followed the tested exchange"
            );
        }
    });
    let conn = duplex::initiate(stream, &client.private, daemon.public).unwrap();
    (Control::new(conn), server)
}

#[test]
fn live_commit_preserves_both_folded_answers_without_replay() {
    use layerfs_history::CommitOutcome;
    use layerfs_protocol::daemon::{CommitControl, MergedCommit, WindowsCommit};
    use layerfs_sandbox::route::daemon::workspace::CommitReply;

    let request = WindowsCommit {
        attempt: Some(layerfs_history::CommitAttempt::from_bytes([0x5a; 16])),
        control: CommitControl {
            token: token(),
            force: false,
            message: None,
            caller: None,
            expected: None,
        },
        mount: 6,
        files: vec!["note.txt".into()],
    };
    let outcome = CommitOutcome::UpToDate {
        head: None,
        root: layerfs_content::ObjectId::for_bytes(b"branch root"),
    };
    let merged = Box::new(MergedCommit {
        outcome: outcome.clone(),
        from: None,
        head: None,
        lww: Vec::new(),
    });
    for (reply, expected) in [
        (
            Reply::Folded(outcome.clone()),
            CommitReply::Folded(Box::new(outcome)),
        ),
        (
            Reply::MergeFolded(merged.clone()),
            CommitReply::MergeFolded(merged),
        ),
    ] {
        let (mut control, server) = exchange(
            Request::WindowsCommit(Box::new(request.clone())),
            Some(reply),
            false,
        );
        let answer = WorkspaceApi::from_control(&mut control).commit_unc(request.clone());
        drop(control);
        server.join().unwrap();
        assert_eq!(answer.unwrap(), expected);
    }
}

#[test]
fn each_stage_matches_only_its_own_reply() {
    for (step, reply) in [
        (Step::ReadOnly, offer(None, true)),
        (Step::ReadWrite, offer(None, false)),
        (discovery(), offer(Some(b'Y'), false)),
        (
            Step::Discover {
                letter: b'Z',
                read_only: true,
            },
            offer(Some(b'Z'), true),
        ),
        (Step::Finish(6), closed(6)),
        (Step::Unc { read_only: true }, unc(true)),
        (Step::Unc { read_only: false }, unc(false)),
        (Step::Unc { read_only: false }, writable_child()),
        (Step::ForRename(6), writable_child()),
        (Step::ClosedUnc(6), closed(6)),
        (Step::UnmountUnc(6), closed(6)),
        (Step::UnmountUnc(6), cleaned(6)),
        (Step::ObserveUnc(6), observed(6, 0)),
        (Step::ForRename(6), unc(false)),
        (Step::ObserveUnc(6), observed(6, 3)),
        (
            Step::Detached {
                letter: b'Y',
                mount: 6,
            },
            closed(6),
        ),
    ] {
        let (mut control, server) = channel(step, Some(Reply::WindowsNfs(reply.clone())), false);
        let got = WorkspaceApi::from_control(&mut control)
            .windows_nfs(token(), step)
            .unwrap();
        assert_eq!(got, reply);
        assert!(!format!("{got:?}").contains(NAME));
        assert!(!control.is_failed());
        drop(control);
        server.join().unwrap();
    }
}

#[test]
fn invalid_relative_paths_do_not_consume_a_control_call() {
    let (mut control, server) = channel(
        Step::ObserveUnc(6),
        Some(Reply::WindowsNfs(observed(6, 1))),
        false,
    );
    let mut api = WorkspaceApi::from_control(&mut control);
    for (from, to) in [
        (r"draft\file", r"other\new"),
        (r"draft\file", r"Draft\new"),
        (r"draft\file", r"draft\..\new"),
        (r"draft\file", r"draft\FILE"),
        (r"draft\file", r"draft\CON"),
        (r"\draft\file", r"\draft\new"),
        (r"draft\\file", r"draft\\new"),
        (r"draft\file", r"draft\new."),
        (r"draft\file", r"draft\new:stream"),
        (r"draft\file", r"draft\new "),
        (r"D:\draft\file", r"D:\draft\new"),
        (r"\\host\share\file", r"\\host\share\new"),
    ] {
        let err = api.rename_unc_sibling(token(), 6, from, to).unwrap_err();
        assert_eq!(err.code, "InvalidInput");
    }
    assert_eq!(
        api.windows_nfs(token(), Step::ObserveUnc(6)).unwrap(),
        observed(6, 1)
    );
    drop(control);
    server.join().unwrap();
}

#[test]
fn full_paths_require_the_original_root_and_the_same_parent() {
    use std::path::Path;
    let offer = unc(false);
    let root = offer.unc_root().unwrap();
    for (old, new) in [
        (r"Y:\reports\item".into(), r"Z:\reports\new".into()),
        (r"Y:\reports\item".into(), r"y:\reports\new".into()),
        (r"Y:\reports\item".into(), r"Y:\else\new".into()),
        (r"Y:\reports\item".into(), r"Y:\reports\..\new".into()),
        (r"Y:\reports\item".into(), r"Y:\reports\\new".into()),
        (r"Y:\reports\item".into(), "leaf".into()),
        (r"Y:item".into(), r"Y:new".into()),
        (r"Y:\reports\item".into(), format!(r"{root}\reports\new")),
        (format!(r"{root}\reports\item"), r"Y:\reports\new".into()),
        (r"\\?\Y:\reports\item".into(), r"\\?\Y:\reports\new".into()),
        (r"Y:/reports/item".into(), r"Y:/reports/new".into()),
        (format!(r"{root}x\file"), format!(r"{root}x\new")),
        (format!(r"{root}\dir\file"), format!(r"{root}\new")),
        (format!(r"{root}\dir\file"), format!(r"{root}\other\new")),
        (format!(r"{root}\file"), format!(r"{root}\.\new")),
        (format!(r"{root}\file"), format!(r"{root}\\new")),
        (format!(r"{root}\file"), "new".to_owned()),
        (format!(r"{root}\file"), format!(r"{root}\NUL")),
        (
            format!(r"{root}\file"),
            format!(r"{root}\.nfs.01234567.0000"),
        ),
    ] {
        let (mut ctl, server) = channel(
            Step::ForRename(6),
            Some(Reply::WindowsNfs(offer.clone())),
            false,
        );
        let error = WorkspaceApi::from_control(&mut ctl)
            .rename_unc_paths(token(), 6, Path::new(&old), Path::new(&new))
            .unwrap_err();
        assert_eq!(error.code, "InvalidInput");
        assert!(!format!("{error:?}").contains(&NAME[1..]));
        assert!(!ctl.is_failed());
        drop(ctl);
        server.join().unwrap();
    }
}

fn quarantine(step: Step, reply: Option<Reply>, wrong_id: bool, phase: ControlPhase) {
    let (mut control, server) = channel(step, reply, wrong_id);
    let failure = WorkspaceApi::from_control(&mut control)
        .windows_nfs(token(), step)
        .unwrap_err();
    assert!(failure.attempted());
    assert!(!format!("{failure:?} {failure}").contains(NAME));
    let OperationCause::Exchange(exchange) = failure.cause else {
        panic!("missing exchange custody")
    };
    assert_eq!(exchange.phase, phase);
    assert_eq!(exchange.received.is_some(), phase == ControlPhase::Validate);
    assert!(control.is_failed());
    let refused = control.call(Request::Status(token())).unwrap_err();
    assert!(!refused.attempted);
    assert_eq!(refused.phase, ControlPhase::Encode);
    drop(control);
    server.join().unwrap();
}

#[test]
fn a_mismatched_reply_quarantines_the_connection_without_replay() {
    let mut other = offer(Some(b'Y'), false);
    other.token.namespace += 1;
    for (step, wrong) in [
        (discovery(), other),
        (Step::ReadOnly, unc(true)),
        (Step::ReadWrite, unc(false)),
        (Step::Unc { read_only: false }, offer(None, false)),
        (Step::Unc { read_only: true }, unc(false)),
        (Step::ClosedUnc(6), closed(7)),
        (Step::UnmountUnc(6), closed(7)),
        (Step::UnmountUnc(6), cleaned(7)),
        (Step::ClosedUnc(6), cleaned(6)),
        (Step::ObserveUnc(6), cleaned(6)),
        (Step::Finish(6), cleaned(6)),
        (Step::UnmountUnc(6), observed(6, 1)),
        (Step::UnmountUnc(6), unc(true)),
        (Step::ClosedUnc(6), observed(6, 1)),
        (Step::ObserveUnc(6), closed(6)),
        (Step::ForRename(6), unc(true)),
        (Step::ForRename(7), unc(false)),
        (Step::ForRename(6), offer(None, false)),
        (Step::ForRename(6), offer(Some(b'Y'), false)),
        (Step::ForRename(6), closed(6)),
        (Step::ForRename(6), observed(6, 1)),
        (Step::ObserveUnc(6), unc(false)),
        (Step::ObserveUnc(6), observed(7, 1)),
        (Step::Finish(6), observed(6, 1)),
        (discovery(), unc(false)),
        (discovery(), offer(Some(b'Z'), false)),
        (discovery(), offer(Some(b'Y'), true)),
        (discovery(), offer(None, false)),
        (Step::ReadOnly, offer(None, false)),
        (Step::ReadWrite, offer(Some(b'Y'), false)),
        (Step::ReadWrite, closed(6)),
        (Step::Finish(6), offer(None, true)),
        (Step::Finish(6), closed(7)),
        (
            Step::Detached {
                letter: b'Y',
                mount: 6,
            },
            closed(8),
        ),
    ] {
        quarantine(
            step,
            Some(Reply::WindowsNfs(wrong)),
            false,
            ControlPhase::Validate,
        );
    }
    quarantine(
        discovery(),
        Some(Reply::WindowsNfs(offer(Some(b'Y'), false))),
        true,
        ControlPhase::Validate,
    );
}

#[test]
fn a_lost_reply_remains_an_attempt_and_is_not_replayed() {
    quarantine(Step::Finish(6), None, false, ControlPhase::Receive);
}

#[test]
fn an_unknown_close_keeps_the_original_request_and_checks_correlation() {
    let refused = || {
        Reply::Refused(ControlRefusal {
            code: ControlCode::Unknown,
            phase: "windows:detach".into(),
            moved: None,
            published: None,
            detail: "not drained".into(),
        })
    };
    let step = Step::Detached {
        letter: b'Y',
        mount: 6,
    };
    let (mut control, server) = channel(step, Some(refused()), false);
    let failure = WorkspaceApi::from_control(&mut control)
        .windows_nfs(token(), step)
        .unwrap_err();
    assert!(matches!(failure.request, Request::WindowsNfs(actual)
        if actual.token == token() && actual.step == step));
    assert!(matches!(failure.cause, OperationCause::Remote(r)
        if r.code == ControlCode::Unknown && r.phase == "windows:detach"
        && r.detail == "not drained" && r.published.is_none()));
    assert!(!control.is_failed());
    drop(control);
    server.join().unwrap();
    quarantine(step, Some(refused()), true, ControlPhase::Validate);
}

#[path = "../../../../engine/crates/layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../../../../engine/crates/layerfs-daemon/tests/windows_nfs/fixture.rs"]
mod fixture;

#[path = "support/windows_alias.rs"]
mod windows_alias;

mod live {
    use super::{client::Client, fixture, *};
    use layerfs_history::CommitOutcome;
    use layerfs_persistence::PostgresSelection;
    use layerfs_protocol::daemon::{Activity, ControlCode, DaemonPhase, HelloRequest, MountPhase};
    use std::{
        fs,
        path::{Path, PathBuf},
        time::Instant,
    };

    fn start(url: &str, schema: &str, dir: &Path) -> (fixture::Process, Control) {
        start_as(url, schema, dir, None)
    }
    fn start_as(
        url: &str,
        schema: &str,
        dir: &Path,
        ids: Option<(u32, u32)>,
    ) -> (fixture::Process, Control) {
        let exe = PathBuf::from(
            std::env::var_os("LAYERFS_TEST_DAEMON").expect("path to the test daemon"),
        );
        assert!(exe.is_absolute() && exe.is_file());
        let (process, connection) = match ids {
            Some(pair) => fixture::launch_for(&exe, url, schema, dir, pair),
            None => fixture::launch(&exe, url, schema, dir),
        };
        let mut control = Control::new(connection);
        let hello = control
            .call(Request::Hello(HelloRequest {
                expected_instance: None,
                wait_for_store: false,
            }))
            .unwrap();
        assert!(matches!(hello,Reply::Hello(status) if status.phase==DaemonPhase::ControlReady));
        (process, control)
    }

    fn export(
        api: &mut WorkspaceApi<'_>,
        token: WorkspaceToken,
        read_only: bool,
    ) -> (u64, Client, Vec<u8>) {
        let step = if read_only {
            Step::ReadOnly
        } else {
            Step::ReadWrite
        };
        let reply = api.windows_nfs(token, step).unwrap();
        assert_eq!(reply.token, token);
        let endpoint = reply.endpoint.unwrap();
        assert_eq!(endpoint.letter, None);
        assert_eq!(endpoint.read_only, read_only);
        let status = api.status(token).unwrap();
        assert_eq!(status.activity, Activity::Attaching);
        let kernel = status.kernel.unwrap();
        assert_eq!(kernel.phase, MountPhase::Attaching);
        assert!(kernel.ready.is_none());
        let mut client = Client::connect(([127, 0, 0, 1], endpoint.port).into(), 501, 20);
        let root = client.mnt(&endpoint.path);
        (reply.mount, client, root)
    }

    fn finish(api: &mut WorkspaceApi<'_>, token: WorkspaceToken, id: u64, client: Client) {
        drop(client);
        let reply = api.windows_nfs(token, Step::Finish(id)).unwrap();
        assert_eq!(reply.token, token);
        assert_eq!(reply.mount, id);
        assert!(reply.endpoint.is_none());
    }

    fn close(api: &mut WorkspaceApi<'_>, token: WorkspaceToken, dir: &Path) {
        api.release_unattached(token).unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            match api.status(token) {
                Err(pending)
                    if matches!(&pending.cause, OperationCause::Remote(r)
                        if r.code == ControlCode::Busy && r.detail == "Workspace cleanup pending")
                        && Instant::now() < deadline =>
                {
                    std::thread::yield_now()
                }
                Err(reason) => {
                    assert!(
                        matches!(reason.cause,OperationCause::Remote(refusal) if refusal.code==ControlCode::Failed && refusal.phase=="owner submission")
                    );
                    let file = dir.join(format!("{}.sqlite", token.namespace));
                    assert!(file.is_file());
                    println!("NOT_CLEANED {}", file.display());
                    break;
                }
                _ => panic!("cleanup must report retained overlay"),
            }
        }
    }

    #[test]
    #[ignore = "needs an isolated PostgreSQL Store and the Windows test daemon"]
    fn sdk_publishes_reopens_and_observes_a_lost_daemon_once() {
        let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
        let pid = std::process::id();
        let schema = format!("win_sdk_{pid}");
        let branch = fixture::seed(&PostgresSelection::new(&url, &schema));
        let home = std::env::temp_dir().join(format!("win-nfs-{pid}-sdk"));
        fs::create_dir(&home).unwrap();
        let first = home.join("first");
        let (mut worker, mut channel) = start(&url, &schema, &first);
        let mut api = WorkspaceApi::from_control(&mut channel);
        let id = |n| WorkspaceId::from_authority([n; 32]).unwrap();
        let x = api.bind(id(31), branch).unwrap().token;
        let y = api.bind(id(32), branch).unwrap().token;
        assert_ne!(x.namespace, y.namespace);
        let (a, mut writer, root) = export(&mut api, x, false);
        let (b, mut peer, snapshot) = export(&mut api, y, true);
        let file = writer.touch(&root, b"new", 0o644).unwrap().handle;
        let data: Vec<u8> = (0..70003).map(|i| (i * 29) as u8).collect();
        writer.write_all(&file, 0, &data, 16384);
        writer.commit(&file).unwrap();
        writer.rename(&root, b"new", &root, b"saved").unwrap();
        assert_eq!(peer.lookup(&snapshot, b"saved").unwrap_err(), 2);
        assert!(matches!(peer.touch(&snapshot, b"denied", 0o644), Err(30)));
        assert!(
            matches!(api.commit(x).unwrap_err().cause,OperationCause::Remote(r) if r.code==ControlCode::Busy)
        );
        finish(&mut api, x, a, writer);
        let CommitOutcome::Committed {
            record,
            displaced: None,
        } = api.commit(x).unwrap()
        else {
            panic!("missing Commit")
        };
        println!("SDK Commit {:?}", record.id);
        assert_eq!(peer.lookup(&snapshot, b"saved").unwrap_err(), 2);
        finish(&mut api, y, b, peer);
        close(&mut api, y, &first);
        close(&mut api, x, &first);
        let z = api.bind(id(33), branch).unwrap().token;
        let (_, mut live, root) = export(&mut api, z, false);
        let file = live.lookup(&root, b"saved").unwrap().0;
        assert!(live.read_all(&file, 8192) == data);
        live.write_all(&file, 0, b"dirty", 5);
        live.commit(&file).unwrap();
        assert_eq!(&live.read_all(&file, 8192)[..5], b"dirty");
        worker.terminate();
        drop(live);
        let lost = api.status(z).unwrap_err();
        assert!(matches!(lost.cause, OperationCause::Exchange(_)));
        assert!(channel.is_failed());
        let retained = first.join(format!("{}.sqlite", z.namespace));
        let before = fs::read(&retained).unwrap();
        println!("NOT_CLEANED {}", retained.display());
        let second = home.join("second");
        let (mut other, mut fresh) = start(&url, &schema, &second);
        let mut recovered = WorkspaceApi::from_control(&mut fresh);
        let reopened = recovered.bind(id(34), branch).unwrap().token;
        assert_eq!(
            recovered
                .status(reopened)
                .unwrap()
                .binding
                .branch
                .head_commit,
            Some(record.id)
        );
        let (c, mut reader, root) = export(&mut recovered, reopened, true);
        let saved = reader.lookup(&root, b"saved").unwrap().0;
        assert!(reader.read_all(&saved, 8192) == data);
        assert_eq!(reader.lookup(&root, b"new").unwrap_err(), 2);
        finish(&mut recovered, reopened, c, reader);
        close(&mut recovered, reopened, &second);
        other.terminate();
        assert!(fs::read(&retained).unwrap() == before);
    }

    const ANON: u32 = u32::MAX - 1;
    fn unc_path(
        api: &mut WorkspaceApi<'_>,
        token: WorkspaceToken,
        read_only: bool,
    ) -> (u64, PathBuf, WindowsNfsEndpoint) {
        let offered = api.windows_nfs(token, Step::Unc { read_only }).unwrap();
        assert_eq!(offered.token, token);
        assert!(offered.unmount_replies.is_none());
        let root = PathBuf::from(offered.unc_root().unwrap());
        let endpoint = offered.endpoint.unwrap();
        assert!(endpoint.unc && endpoint.read_only == read_only && endpoint.letter.is_none());
        let host = WindowsNfsEndpoint::unc_host(token);
        for program in [client::MOUNT, client::NFS] {
            for tcp in [false, true] {
                assert_eq!(fixture::getport(host, program, tcp), endpoint.port);
            }
        }
        (offered.mount, root, endpoint)
    }
    fn check_windows_read(
        api: &mut WorkspaceApi<'_>,
        token: WorkspaceToken,
        mount: u64,
        ep: WindowsNfsEndpoint,
        root: &Path,
        bytes: &[u8],
    ) {
        let read = Instant::now();
        assert!(fs::read(root.join("via-sdk")).unwrap() == bytes);
        println!(
            "CHECK SDK native read took {} ms",
            read.elapsed().as_millis()
        );
        let host = WindowsNfsEndpoint::unc_host(token);
        let count = |api: &mut WorkspaceApi<'_>| {
            let response = api.windows_nfs(token, Step::ObserveUnc(mount)).unwrap();
            assert_eq!((response.token, response.mount), (token, mount));
            assert!(response.endpoint.is_none());
            response.unmount_replies.unwrap()
        };
        // This independent reader sends MNT but no UMNT. The comparison
        // establishes delivery separately from the redirector's idle probe.
        let mut observer = Client::connect((host, ep.port).into(), ANON, ANON);
        let parent = observer.mnt(&ep.path);
        let file = observer.lookup(&parent, b"via-sdk").unwrap().0;
        assert!(observer.read_all(&file, 8192) == bytes);
        drop(observer);
        println!("CHECK SDK Windows and TCP bytes {}", bytes.len());
        fixture::wait_for_late_umnt("SDK", &root.join("via-sdk"), || count(api));
        assert_eq!(api.status(token).unwrap().activity, Activity::Attaching);
        assert!(
            matches!(api.commit(token).unwrap_err().cause,OperationCause::Remote(r) if r.code==ControlCode::Busy)
        );
        let closed = api.windows_nfs(token, Step::ClosedUnc(mount)).unwrap();
        assert_eq!((closed.token, closed.mount), (token, mount));
        assert!(closed.endpoint.is_none() && closed.unmount_replies.is_none());
        let _tcp = TcpListener::bind((host, 111)).unwrap();
        let _udp = std::net::UdpSocket::bind((host, 111)).unwrap();
    }
    #[test]
    #[ignore = "requires opt-in, ordinary Windows session, Client for NFS with default IDs and delayed UMNT, loopback TCP/UDP 111 and private PostgreSQL"]
    fn system_unc_sdk_observes_and_commits_after_close() {
        system_reopen(false, false);
    }

    #[test]
    #[ignore = "requires the live SDK fixtures and an isolated logon with Y: exclusively reserved"]
    fn system_unc_sdk_alias_rename_restart() {
        system_reopen(false, true);
    }

    #[test]
    #[ignore = "requires opt-in, ordinary Windows session, Client for NFS with default IDs and delayed UMNT, loopback TCP/UDP 111 and private PostgreSQL"]
    fn system_unc_sdk_lists_every_directory_across_restart() {
        system_reopen(true, false);
    }

    fn paged_names(root: &Path, create: bool) {
        use std::collections::BTreeSet;
        let parent = root.join("wide");
        // More names than a single 32 KiB Windows READDIRPLUS reply.
        let mut wanted = (0..311)
            .map(|i| format!("entry-{i:04}"))
            .collect::<BTreeSet<_>>();
        if create {
            fs::create_dir(&parent).unwrap();
            for name in &wanted {
                fs::create_dir(parent.join(name)).unwrap();
            }
        }
        for item in fs::read_dir(&parent).unwrap() {
            let entry = item.unwrap();
            assert!(entry.file_type().unwrap().is_dir());
            let name = entry.file_name().into_string().unwrap();
            assert!(wanted.remove(&name), "unknown or duplicate directory name");
        }
        assert!(wanted.is_empty(), "missing {} directories", wanted.len());
        println!("CHECK SDK all 311 directory names, writer {create}");
    }

    fn rename_windows_paths(
        api: &mut WorkspaceApi<'_>,
        token: WorkspaceToken,
        mount: u64,
        root: &Path,
        ep: &WindowsNfsEndpoint,
        alias: bool,
    ) {
        use std::io::Write;
        let dir = root.join("reports");
        let before = dir.join("draft");
        let after = dir.join("ready");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&before).unwrap();
        let source = before.join("item.txt");
        let target = before.join("final report.txt");
        let collision = before.join("occupied");
        for (path, content) in [
            (&source, b"saved bytes".as_slice()),
            (&collision, b"preserve me".as_slice()),
        ] {
            let mut file = fs::File::create_new(path).unwrap();
            file.write_all(content).unwrap();
            file.sync_all().unwrap();
        }
        let host = WindowsNfsEndpoint::unc_host(token);
        let mut wire = Client::connect((host, ep.port).into(), ANON, ANON);
        let top = wire.mnt(&ep.path);
        let parent = wire.lookup(&top, b"reports").unwrap().0;
        let child = wire.lookup(&parent, b"draft").unwrap().0;
        let file = wire.lookup(&child, b"item.txt").unwrap().0;
        let kept = wire.lookup(&child, b"occupied").unwrap().0;
        let private = ep.path.strip_prefix("/layerfs/").unwrap();
        let parent_only = PathBuf::from(format!(r"\\{host}\layerfs"));
        let other = parent_only.join(format!("{private}x"));
        let refused = [
            (source.clone(), dir.join("wrong")),
            (source.clone(), root.join("wrong")),
            (source.clone(), before.join(r"..\other")),
            (source.clone(), before.join(r".\other")),
            (source.clone(), before.join("ITEM.txt")),
            (source.clone(), before.join("LPT1")),
            (source.clone(), parent_only.join(r"reports\draft\wrong")),
            (source.clone(), other.join(r"reports\draft\wrong")),
            (other.join(r"reports\draft\name"), target.clone()),
            (source.clone(), PathBuf::from("leaf")),
            (PathBuf::from(r"reports\draft\item.txt"), target.clone()),
            (source.clone(), PathBuf::from(r"D:\wrong")),
        ];
        for (old, new) in refused {
            let err = api.rename_unc_paths(token, mount, &old, &new).unwrap_err();
            assert_eq!(err.code, "InvalidInput");
            assert!(!format!("{err:?}").contains(private));
        }
        let err = api
            .rename_unc_paths(token, mount, &source, &collision)
            .unwrap_err();
        assert_eq!(err.code, "Exists");
        assert!(wire.lookup(&child, b"occupied").unwrap().0 == kept);
        assert!(wire.read_all(&kept, 8192) == b"preserve me");
        assert!(wire.lookup(&child, b"item.txt").unwrap().0 == file);
        let letter = alias.then(|| windows_alias::Alias::attach(root));
        let (old_file, new_file, old_dir, new_dir) = if alias {
            let dir = Path::new(r"Y:\reports\draft");
            let old = dir.join("item.txt");
            let occupied = dir.join("occupied");
            let err = api
                .rename_unc_paths(token, mount, &occupied, &old)
                .unwrap_err();
            assert_eq!(err.code, "Exists");
            assert!(wire.lookup(&child, b"occupied").unwrap().0 == kept);
            assert!(wire.lookup(&child, b"item.txt").unwrap().0 == file);
            (
                old,
                dir.join("final report.txt"),
                dir.to_owned(),
                PathBuf::from(r"Y:\reports\ready"),
            )
        } else {
            (source, target, before, after.clone())
        };
        api.rename_unc_paths(token, mount, &old_file, &new_file)
            .unwrap();
        assert_eq!(wire.lookup(&child, b"item.txt").err(), Some(2));
        assert!(wire.lookup(&child, b"final report.txt").unwrap().0 == file);
        api.rename_unc_paths(token, mount, &old_dir, &new_dir)
            .unwrap();
        assert_eq!(wire.lookup(&parent, b"draft").err(), Some(2));
        assert!(wire.lookup(&parent, b"ready").unwrap().0 == child);
        assert!(wire.read_all(&file, 8192) == b"saved bytes");
        assert!(fs::read(after.join("final report.txt")).unwrap() == b"saved bytes");
        if alias {
            drop(letter);
            let err = api
                .rename_unc_paths(
                    token,
                    mount,
                    Path::new(r"Y:\reports\ready\final report.txt"),
                    Path::new(r"Y:\reports\ready\stale.txt"),
                )
                .unwrap_err();
            assert_eq!(err.code, "InvalidInput");
            assert!(!format!("{err:?}").contains(private));
            assert!(wire.lookup(&child, b"final report.txt").unwrap().0 == file);
            assert_eq!(wire.lookup(&child, b"stale.txt").err(), Some(2));
            println!("CHECK SDK refused a released letter");
            println!("CHECK SDK verified DOS paths preserved file, folder and occupied handles");
        } else {
            println!("CHECK SDK full Windows paths preserved file, folder and occupied handles");
        }
    }

    fn system_reopen(wide: bool, alias: bool) {
        use std::io::Write;
        assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
        let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
        let pid = std::process::id();
        let schema = format!("win_unc_sdk_{pid}");
        let branch = fixture::seed(&PostgresSelection::new(&url, &schema));
        let home = std::env::temp_dir().join(format!("win-nfs-{pid}-sdk-unc"));
        fs::create_dir(&home).unwrap();
        let id = |n| WorkspaceId::from_authority([n; 32]).unwrap();
        let first = home.join("writer");
        let ids = Some((ANON, ANON));
        let (mut worker, mut control) = start_as(&url, &schema, &first, ids);
        let old = worker.0.id();
        let mut api = WorkspaceApi::from_control(&mut control);
        let x = api
            .bind(id(if wide { 108 } else { 106 }), branch)
            .unwrap()
            .token;
        let (a, root, export) = unc_path(&mut api, x, false);
        println!("CHECK SDK creating through Windows");
        let bytes: Vec<u8> = (0..70169).map(|n| ((n * 47 + 11) % 251) as u8).collect();
        let opened = Instant::now();
        let mut out = fs::File::create_new(root.join("via-sdk")).unwrap();
        println!(
            "CHECK SDK create returned at {} ms",
            opened.elapsed().as_millis()
        );
        out.write_all(&bytes).unwrap();
        out.sync_all().unwrap();
        drop(out);
        println!("CHECK SDK flushed and closed writer");
        if wide {
            paged_names(&root, true);
        } else {
            rename_windows_paths(&mut api, x, a, &root, &export, alias);
        }
        check_windows_read(&mut api, x, a, export, &root, &bytes);
        let CommitOutcome::Committed {
            record,
            displaced: None,
        } = api.commit(x).unwrap()
        else {
            panic!("missing UNC Commit")
        };
        println!("CHECK SDK Commit {:?}", record.id);
        close(&mut api, x, &first);
        worker.terminate();
        drop(control);
        let next = home.join("reader");
        let (mut worker, mut control) = start_as(&url, &schema, &next, ids);
        assert_ne!(worker.0.id(), old);
        let mut api = WorkspaceApi::from_control(&mut control);
        let y = api
            .bind(id(if wide { 109 } else { 107 }), branch)
            .unwrap()
            .token;
        assert_eq!(
            api.status(y).unwrap().binding.branch.head_commit,
            Some(record.id)
        );
        let (b, root, export) = unc_path(&mut api, y, true);
        println!("CHECK SDK restart {old} -> {}", worker.0.id());
        if wide {
            paged_names(&root, false);
        } else {
            let ready = root.join(r"reports\ready");
            let saved = ready.join("final report.txt");
            assert!(fs::read(&saved).unwrap() == b"saved bytes");
            assert!(fs::read(ready.join("occupied")).unwrap() == b"preserve me");
            assert_eq!(
                fs::metadata(ready.join("item.txt")).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            assert_eq!(
                fs::metadata(root.join(r"reports\draft"))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::NotFound
            );
            assert_eq!(
                api.rename_unc_paths(y, b, &saved, &ready.join("refused"))
                    .unwrap_err()
                    .code,
                "InvalidInput"
            );
            assert!(fs::read(&saved).unwrap() == b"saved bytes");
            println!("CHECK SDK full Windows paths after Commit and restart");
        }
        check_windows_read(&mut api, y, b, export, &root, &bytes);
        close(&mut api, y, &next);
        worker.terminate();
        println!("CHECK SDK verified Windows readback {}", bytes.len());
    }
}

#[test]
fn only_checked_letterless_offers_have_a_private_unc_root() {
    let mut response = unc(false);
    assert_eq!(
        response.unc_root().unwrap(),
        format!(r"\\127.0.8.8\{}", &NAME[1..])
    );
    assert!(!format!("{response:?}").contains(&NAME[1..]));
    assert!(offer(None, true).unc_root().is_err());
    assert!(offer(Some(b'D'), false).unc_root().is_err());
    assert!(closed(6).unc_root().is_err());
    response.endpoint.as_mut().unwrap().letter = Some(b'Z');
    assert!(response.unc_root().is_err());
    response.endpoint.as_mut().unwrap().letter = None;
    response.endpoint.as_mut().unwrap().path.push_str("/more");
    assert!(response.unc_root().is_err());
}

#[test]
fn only_writable_unc_can_have_a_separate_public_directory() {
    let response = writable_child();
    let child = "abcdef0123456789abcdef0123456789";
    assert_eq!(
        response.unc_root().unwrap(),
        format!(r"\\127.0.8.8\layerfs\{child}")
    );
    let text = format!("{response:?}");
    assert!(!text.contains(&NAME[1..]) && !text.contains(child));
    for path in [
        format!("{NAME}{NAME}"),
        format!("//layerfs/{child}"),
        format!("/layerfs/{}", child.to_ascii_uppercase()),
        format!("/layerfs/{}", &child[..31]),
        format!("/layerfs/{child}/more"),
        format!("/layerfs//{child}"),
        format!("/other/{child}"),
        format!("/LAYERFS/{child}"),
        format!("{NAME}/{}", child.to_ascii_uppercase()),
        format!("{NAME}/{}", &child[..31]),
        format!("{NAME}/{child}/more"),
        format!("{NAME}//{child}"),
        format!(r"{NAME}\{child}"),
    ] {
        let mut bad = response.clone();
        bad.endpoint.as_mut().unwrap().path = path;
        assert!(bad.unc_root().is_err());
    }
    let mut ro = response;
    ro.endpoint.as_mut().unwrap().read_only = true;
    assert!(ro.unc_root().is_err());
}

#[test]
fn a_writable_child_cannot_decode_as_a_single_component_offer() {
    for (value, tag) in [(writable_child(), 12), (unc(false), 8), (unc(true), 7)] {
        let path_len = value.endpoint.as_ref().unwrap().path.len();
        let answer = Answer {
            id: 1,
            reply: Reply::WindowsNfs(value),
        };
        let bytes = answer.encode().unwrap();
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
        // The discriminant precedes a two-byte port and the final path.
        let at = bytes.len() - path_len - 3;
        assert_eq!(bytes[at], tag);
        for wrong in [7, 8, 12, 255] {
            if wrong != tag && (tag == 12 || wrong == 12 || wrong == 255) {
                let mut other = bytes.clone();
                other[at] = wrong;
                assert!(Answer::decode(&other).is_err());
            }
        }
        for end in at..bytes.len() {
            assert!(Answer::decode(&bytes[..end]).is_err());
        }
        if tag == 12 {
            let mut broken = bytes.clone();
            broken[at + 4] = b'L';
            assert!(Answer::decode(&broken).is_err());
        }
    }
}

#[test]
fn cleanup_requires_a_distinct_terminal_receipt() {
    for (reply, tag) in [(closed(6), 3), (cleaned(6), 13)] {
        let answer = Answer {
            id: 7,
            reply: Reply::WindowsNfs(reply),
        };
        let bytes = answer.encode().unwrap();
        assert_eq!(bytes.last(), Some(&tag));
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
        assert!(Answer::decode(&bytes[..bytes.len() - 1]).is_err());
    }
    for mut reply in [writable_child(), unc(true), observed(6, 1)] {
        reply.cleaned = true;
        assert!(reply.unc_root().is_err());
        let answer = Answer {
            id: 8,
            reply: Reply::WindowsNfs(reply),
        };
        assert!(answer.encode().is_err());
    }
}
