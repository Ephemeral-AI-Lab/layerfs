//! The real Workspace registry and its existing status, Commit and unmount
//! controls. Absence of a Windows drive must never become a Ready reply.
use super::{seed, start, Client};
use layerfs_daemon::{
    workspace::{Failure, Service, WindowsNfsAccess},
    OwnerError,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_persistence::PostgresSelection;
use layerfs_protocol::daemon::{
    Activity, CommitControl, ControlCode, MountPhase, Reply, Request, WorkspaceStatus,
    WorkspaceToken,
};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn bind(service: &Service, branch: BranchId, tag: u8) -> WorkspaceToken {
    let workspace = WorkspaceId::from_authority([tag; 32]).unwrap();
    let reply = service
        .execute_control(&Request::Mount { workspace, branch })
        .unwrap()
        .reply;
    let Reply::Bound { token, .. } = reply else {
        panic!("bind did not return a token")
    };
    assert_eq!(token.workspace, workspace);
    token
}
fn status(service: &Service, token: WorkspaceToken) -> Box<WorkspaceStatus> {
    let Reply::Status(status) = service
        .execute_control(&Request::Status(token))
        .unwrap()
        .reply
    else {
        panic!("missing status")
    };
    assert_eq!(status.token, token);
    assert!(status.local_failure.is_none());
    status
}
fn commit(token: WorkspaceToken) -> Request {
    Request::Commit(CommitControl {
        token,
        force: false,
        message: Some("windows direct".into()),
        caller: None,
        expected: None,
    })
}
fn close(token: WorkspaceToken) -> Request {
    Request::ReleaseUnattached(token)
}

fn retire(service: &Service, token: WorkspaceToken, dir: &Path) {
    assert!(
        matches!(service.execute_control(&close(token)).unwrap().reply,Reply::Unmounted(t)if t==token)
    );
    assert!(matches!(
        service.execute_control(&Request::Locate(token.workspace)),
        Err(Failure::Rejected(ControlCode::Missing, _))
    ));
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match service.execute_control(&Request::Status(token)) {
            Err(Failure::Rejected(ControlCode::Busy, "Workspace cleanup pending"))
                if Instant::now() < until =>
            {
                std::thread::yield_now()
            }
            Err(Failure::Owner(OwnerError::Retained(cause))) => {
                assert!(
                    matches!(cause.as_ref(),OwnerError::Deletion{cause,..}if cause.kind()==std::io::ErrorKind::Unsupported),
                    "{cause:?}"
                );
                let file = dir.join(format!("{}.sqlite", token.namespace));
                assert!(file.is_file());
                println!("NOT_CLEANED {}", file.display());
                break;
            }
            other => panic!("unexpected terminal result {other:?}"),
        }
    }
}
#[test]
#[ignore = "needs a private PostgreSQL database"]
fn control_keeps_tcp_ownership_until_finish() {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let selection = PostgresSelection::new(&url, format!("nfs_control_{pid}"));
    let branch = seed(&selection);
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-control"));
    fs::create_dir(&home).unwrap();
    let dir = home.join("control");
    let (store, owner) = start(&selection, &dir);
    let service = Service::new(store.clone(), &owner);
    let x = bind(&service, branch, 41);
    let y = bind(&service, branch, 42);
    let rw = WindowsNfsAccess::ReadWrite;
    let ro = WindowsNfsAccess::ReadOnly;
    let stale = WorkspaceToken {
        workspace: x.workspace,
        namespace: y.namespace,
    };
    assert!(service.prepare_windows_nfs(stale, rw, 501, 20).is_err());
    let writer = service.prepare_windows_nfs(x, rw, 501, 20).unwrap();
    let peer = service.prepare_windows_nfs(y, ro, 501, 20).unwrap();
    assert_ne!(writer.address(), peer.address());
    assert!(writer.path() != peer.path());
    let mut a = Client::connect(writer.address(), 501, 20);
    let mut b = Client::connect(peer.address(), 501, 20);
    assert!(a.try_mnt(peer.path()).is_err());
    let root = a.mnt(writer.path());
    let old = b.mnt(peer.path());
    let file = a.touch(&root, b"marker", 0o644).unwrap().handle;
    a.write_all(&file, 0, b"before", 6);
    a.commit(&file).unwrap();
    let live = status(&service, x);
    assert_eq!(live.activity, Activity::Attaching);
    let kernel = live.kernel.unwrap();
    assert_eq!(kernel.phase, MountPhase::Attaching);
    assert!(kernel.ready.is_none());
    let changes = live.local.unwrap();
    assert!(changes.dirty_inodes > 0 && changes.dirty_directory_entries > 0);
    assert!(live.published.is_none());
    assert!(matches!(
        service.prepare_windows_nfs(x, ro, 501, 20),
        Err(Failure::Rejected(ControlCode::Busy, _))
    ));
    assert!(matches!(
        service.execute_control(&commit(x)),
        Err(Failure::Rejected(ControlCode::Busy, _))
    ));
    // Release cannot inspect an unsealed export. Both the dirty and
    // clean attachment keep their activity and ownership.
    for token in [x, y] {
        assert!(matches!(
            service.execute_control(&close(token)),
            Err(Failure::Kernel(r)) if r.code == ControlCode::Busy && r.phase == "force:admission"
        ));
    }
    assert_eq!(status(&service, x).activity, Activity::Attaching);
    assert_eq!(status(&service, y).activity, Activity::Attaching);
    assert!(status(&service, x).published.is_none());
    a.write_all(&file, 6, b" and after", 10);
    assert_eq!(a.read_all(&file, 256), b"before and after");
    assert_eq!(b.lookup(&old, b"marker").unwrap_err(), 2);
    assert!(matches!(b.touch(&old, b"blocked", 0o644), Err(30)));
    drop(a);
    assert_eq!(writer.finish().unwrap().retained, 0);
    assert!(matches!(
        service.execute_control(&close(x)),
        Err(Failure::Kernel(r)) if r.code == ControlCode::Busy && r.phase == "windows:dirty"
    ));
    let still_dirty = status(&service, x);
    assert_eq!(still_dirty.token, x);
    let changes = still_dirty.local.unwrap();
    assert!(changes.dirty_inodes > 0 && changes.dirty_directory_entries > 0);
    let receipt = service.execute_control(&commit(x)).unwrap();
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = receipt.reply
    else {
        panic!("expected new head")
    };
    println!("control Commit {:?}", record.id);
    service.reclaim_after_commit(x);
    assert_eq!(
        status(&service, x).binding.branch.head_commit,
        Some(record.id)
    );
    assert!(
        matches!(service.execute_control(&commit(x)).unwrap().reply,Reply::Committed(CommitOutcome::UpToDate{head:Some(id),..})if id==record.id)
    );
    service.reclaim_after_commit(x);
    let again = service.prepare_windows_nfs(x, ro, 501, 20).unwrap();
    let mut c = Client::connect(again.address(), 501, 20);
    let fresh = c.mnt(again.path());
    let after = c.lookup(&fresh, b"marker").unwrap().0;
    assert_eq!(c.read_all(&after, 256), b"before and after");
    drop(c);
    again.finish().unwrap();
    retire(&service, x, &dir);
    assert!(b.getattr(&old).is_ok());
    assert_eq!(b.lookup(&old, b"marker").unwrap_err(), 2);
    drop(b);
    peer.finish().unwrap();
    retire(&service, y, &dir);
    assert_eq!(service.workspaces(), Some(0));
    drop(service);
    assert_eq!(store.read_work().lent, 0);
    owner.stop().unwrap();
}

#[test]
#[ignore = "needs a private PostgreSQL database"]
fn interrupted_direct_clients_block_history_and_retain_custody() {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let selection = PostgresSelection::new(&url, format!("nfs_interrupted_{pid}"));
    let branch = seed(&selection);
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-interrupted"));
    fs::create_dir(&home).unwrap();
    let dir = home.join("interrupted");
    let (store, owner) = start(&selection, &dir);
    let service = Service::new(store, &owner);
    for tag in [61, 62, 63] {
        let token = bind(&service, branch, tag);
        let endpoint = service
            .prepare_windows_nfs(token, WindowsNfsAccess::ReadWrite, 501, 20)
            .unwrap();
        let mut client = Client::connect(endpoint.address(), 501, 20);
        let root = client.mnt(endpoint.path());
        let file = client.touch(&root, b"unconfirmed", 0o644).unwrap().handle;
        client.write_all(&file, 0, b"held", 4);
        if tag == 61 {
            drop(client);
            drop(endpoint);
        } else if tag == 63 {
            // All peers have left, but the last record on the writing
            // connection was truncated. A clean disconnect is insufficient.
            client.interrupt_record();
            assert!(matches!(endpoint.finish(), Err(Failure::Custody(r))
                if r.code == ControlCode::Unknown && r.phase == "windows:detach" && r.published.is_none()));
            println!("CHECK incomplete record kept the dirty mount");
        } else {
            // The controller declared completion too early. A connected
            // client must not be silently forced off and credited as clean.
            assert!(matches!(endpoint.finish(), Err(Failure::Custody(r))
                if r.code == ControlCode::Unknown && r.phase == "windows:detach" && r.published.is_none()));
            drop(client);
        }
        let observed = status(&service, token);
        assert_eq!(observed.activity, Activity::Uncertain);
        let held = observed.kernel.unwrap();
        assert_eq!(held.phase, MountPhase::Attaching);
        assert!(!held.detached && held.ready.is_none());
        assert!(observed
            .broken
            .as_deref()
            .unwrap()
            .contains("Windows NFS client"));
        assert!(observed.published.is_none());
        assert!(service.execute_control(&commit(token)).is_err());
        assert!(service
            .prepare_windows_nfs(token, WindowsNfsAccess::ReadOnly, 501, 20)
            .is_err());
        assert_eq!(status(&service, token).binding.branch.head_commit, None);
        assert!(dir.join(format!("{}.sqlite", token.namespace)).is_file());
        println!("NOT_CLEANED retained namespace {}", token.namespace);
    }
    assert_eq!(service.workspaces(), Some(3));
    drop(service);
    owner.stop().unwrap();
}

fn write_marker(service: &Service, token: WorkspaceToken, bytes: &[u8]) {
    let direct = service
        .prepare_windows_nfs(token, WindowsNfsAccess::ReadWrite, 501, 20)
        .unwrap();
    let mut wire = Client::connect(direct.address(), 501, 20);
    let root = wire.mnt(direct.path());
    let file = wire.touch(&root, b"marker", 0o644).unwrap().handle;
    wire.write_all(&file, 0, bytes, 4);
    wire.commit(&file).unwrap();
    assert_eq!(wire.read_all(&file, 128), bytes);
    drop(wire);
    direct.finish().unwrap();
}

#[test]
#[ignore = "needs a private PostgreSQL database and a child process"]
fn a_new_process_reads_the_published_version_after_loss() {
    use std::process::{Command, Stdio};
    const ROLE: &str = "LAYERFS_TEST_NFS_WRITER";
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let child_of = std::env::var(ROLE).ok().map(|v| v.parse::<u32>().unwrap());
    let id = child_of.unwrap_or_else(std::process::id);
    let home = std::env::temp_dir().join(format!("win-nfs-{id}-loss"));
    let selection = PostgresSelection::new(&url, format!("nfs_loss_{id}"));
    if child_of.is_some() {
        let branch = seed(&selection);
        let dir = home.join("lost");
        let (store, owner) = start(&selection, &dir);
        let service = Service::new(store, &owner);
        let token = bind(&service, branch, 51);
        write_marker(&service, token, b"published");
        let answer = service.execute_control(&commit(token)).unwrap();
        let Reply::Committed(CommitOutcome::Committed {
            record,
            displaced: None,
        }) = answer.reply
        else {
            panic!("history not published")
        };
        service.reclaim_after_commit(token);
        println!(
            "controller process {} committed {:?}",
            std::process::id(),
            record.id
        );
        let live = service
            .prepare_windows_nfs(token, WindowsNfsAccess::ReadWrite, 501, 20)
            .unwrap();
        let mut c = Client::connect(live.address(), 501, 20);
        let root = c.mnt(live.path());
        let file = c.lookup(&root, b"marker").unwrap().0;
        c.write_all(&file, 0, b"unsettled", 9);
        c.commit(&file).unwrap();
        assert_eq!(c.read_all(&file, 128), b"unsettled");
        assert!(status(&service, token).local.unwrap().dirty_inodes > 0);
        // Deliberately leave the owner, registry and TCP connection alive.
        // No Rust destructor, Commit, GC or graceful close in this process.
        std::process::exit(75);
    }
    fs::create_dir(&home).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "control::a_new_process_reads_the_published_version_after_loss",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(ROLE, id.to_string())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    let exit = loop {
        if let Some(exit) = child.try_wait().unwrap() {
            break exit;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("writer process did not reach its loss point");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit.code(), Some(75));
    let old = home.join("lost/1.sqlite");
    assert!(old.is_file());
    println!("NOT_CLEANED {}", old.display());
    let dir = home.join("resumed");
    let (store, owner) = start(&selection, &dir);
    let service = Service::new(store, &owner);
    let token = bind(&service, BranchId::from_authority([13; 16]), 52);
    assert!(status(&service, token).binding.branch.head_commit.is_some());
    let fresh = service
        .prepare_windows_nfs(token, WindowsNfsAccess::ReadOnly, 501, 20)
        .unwrap();
    let mut c = Client::connect(fresh.address(), 501, 20);
    let root = c.mnt(fresh.path());
    let file = c.lookup(&root, b"marker").unwrap().0;
    assert_eq!(c.read_all(&file, 128), b"published");
    drop(c);
    fresh.finish().unwrap();
    retire(&service, token, &dir);
    assert!(old.is_file());
    drop(service);
    owner.stop().unwrap();
}
