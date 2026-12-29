//! An NFS client may hold a write a program has finished until the file is
//! closed. A normal unmount asks the client for those writes before it calls
//! a Workspace clean, and `Drain` (which a status sends first) does too.
//!
//! The flush helper here asks this test for them: it makes the file `asked`
//! and ends once `done` is there, and the test's protocol client, playing the
//! kernel's, sends the held WRITE in between.
use crate::client;
use crate::rig;
use client::Client;
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, Service,
};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{Activity, CommitControl, MountPhase, WorkspaceToken};
use layerfs_protocol::daemon::{ControlCode, ReadyMount, Reply, Request, UnmountControl};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const HELD: &[u8] = b"held by the client\n";

fn shell(script: String) -> Helper {
    Helper(vec!["sh".into(), "-c".into(), script])
}

/// One Workspace served over NFS, with a mount table of its own that lists
/// it until its client unmount ran.
struct Served {
    base: PathBuf,
    rig: Option<rig::Rig>,
    service: Option<Arc<Service>>,
    token: WorkspaceToken,
    ready: ReadyMount,
    client: Mutex<Client>,
}

impl Served {
    fn new(label: &str, flush: impl FnOnce(&Path) -> Helper) -> Self {
        Self::with(label, |base, config| {
            config.mounter.flush = Some(flush(base))
        })
    }

    fn with(label: &str, change: impl FnOnce(&Path, &mut ExportServingConfig)) -> Self {
        let base =
            std::env::temp_dir().join(format!("layerfs-held-{}-{label}", std::process::id()));
        drop(fs::remove_dir_all(&base));
        for folder in ["src", "mounts"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        fs::write(base.join("src/data.txt"), b"as committed        \n").unwrap();
        let table = base.join("table");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(60),
        );
        let mounter = Mounter {
            mount: shell(format!(
                "echo {{dir}} > {}; echo {{export}} > {}",
                table.display(),
                base.join("export-path").display()
            )),
            unmount: shell(format!(": > {}", table.display())),
            force: shell(format!(": > {}", table.display())),
            flush: None,
        };
        let mut config = ExportServingConfig::new(base.join("mounts"), 501, 20, mounter);
        config.mount_table = Some(table);
        change(&base, &mut config);
        let service = rig.service(Arc::new(ExportServing::start(config)));
        let bound = service.execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([71; 32]).unwrap(),
            branch: rig.branch,
        });
        let Reply::Bound { token, .. } = bound.unwrap().reply else {
            panic!("no binding");
        };
        let Reply::Ready(ready) = service
            .execute_control(&Request::Attach(token))
            .unwrap()
            .reply
        else {
            panic!("not ready");
        };
        let port = u16::try_from(ready.receipt.mount_id).unwrap();
        let client = Client::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), 501, 20);
        Self {
            base,
            rig: Some(rig),
            service: Some(service),
            token,
            ready: *ready,
            client: Mutex::new(client),
        }
    }

    fn service(&self) -> &Service {
        self.service.as_ref().unwrap()
    }

    /// Sends the held WRITE.
    fn write_back(&self) {
        let mut nfs = self.client.lock().unwrap();
        let path = fs::read_to_string(self.base.join("export-path")).unwrap();
        let root = nfs.mnt(path.trim());
        let (file, _) = nfs.lookup(&root, b"data.txt").unwrap();
        nfs.write_all(&file, 0, HELD, HELD.len());
    }

    /// Runs `request` while the client holds the write, which it sends when
    /// (and only if) the flush helper asks. Answers whether it was asked.
    fn while_held(&self, request: Request) -> (Result<Reply, Failure>, bool) {
        std::thread::scope(|scope| {
            let call = scope.spawn(|| self.service().execute_control(&request));
            let end = Instant::now() + Duration::from_secs(30);
            while !self.base.join("asked").exists() && !call.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            let asked = self.base.join("asked").exists();
            if asked {
                self.write_back();
                fs::write(self.base.join("done"), b"").unwrap();
            }
            (call.join().unwrap().map(|success| success.reply), asked)
        })
    }

    fn unmount(&self, discard: bool) -> Request {
        Request::Unmount(UnmountControl {
            token: self.token,
            discard,
        })
    }

    fn phase(&self) -> MountPhase {
        let status = self.service().execute_control(&Request::Status(self.token));
        match status.unwrap().reply {
            Reply::Status(status) => status.kernel.expect("kernel block").phase,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        drop(self.service.take());
        drop(self.rig.take());
        drop(fs::remove_dir_all(&self.base));
    }
}

/// Asks the test, and waits at most 20 s for its answer.
fn asking(base: &Path) -> Helper {
    let (asked, done) = (base.join("asked"), base.join("done"));
    shell(format!(
        "touch {}; i=0; while [ ! -e {} ] && [ $i -lt 2000 ]; do sleep 0.01; i=$((i+1)); done",
        asked.display(),
        done.display()
    ))
}

#[test]
fn a_normal_unmount_refuses_a_write_the_client_still_held() {
    let served = Served::new("unmount", asking);
    let (answer, asked) = served.while_held(served.unmount(false));
    let Reply::Dirty(report) = answer.unwrap() else {
        panic!("the Workspace was closed and the held write is gone");
    };
    assert!(asked);
    assert_eq!(report.paths, ["/data.txt"]);
    assert_eq!(served.phase(), MountPhase::Ready);
}

#[test]
fn a_drain_brings_in_a_write_the_client_still_held() {
    let served = Served::new("drain", asking);
    let (answer, asked) = served.while_held(Request::Drain(served.token));
    assert_eq!(answer.unwrap(), Reply::Drained(served.token));
    assert!(asked, "a Drain asks the client");
    let status = served
        .service()
        .execute_control(&Request::Status(served.token));
    let Reply::Status(status) = status.unwrap().reply else {
        panic!("no status");
    };
    assert!(status.local.unwrap().dirty_inodes > 0);
}

/// Neither answer could change: known changes already refuse the unmount, and
/// a discard drops whatever the client holds.
#[test]
fn an_unmount_that_is_refused_or_discards_asks_for_nothing() {
    let served = Served::new("unasked", asking);
    served.write_back();
    let (answer, asked) = served.while_held(served.unmount(false));
    assert!(matches!(answer.unwrap(), Reply::Dirty(_)));
    assert!(!asked);
    let (answer, asked) = served.while_held(served.unmount(true));
    assert_eq!(answer.unwrap(), Reply::Unmounted(served.token));
    assert!(!asked);
}

/// A client that cannot be asked may still hold a write: the unmount is
/// refused before any effect, unless the host no longer lists the mount.
#[test]
fn a_failed_flush_refuses_the_unmount_of_a_listed_mount_only() {
    let served = Served::new("failed", |_| shell("echo no answer >&2; exit 1".into()));
    let refused = served.service().execute_control(&served.unmount(false));
    let Err(Failure::Kernel(failure)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        (failure.code, failure.phase),
        (ControlCode::Failed, "unmount:flush"),
        "{}",
        failure.detail
    );
    assert_eq!(served.phase(), MountPhase::Ready);
    assert!(Path::new(&served.ready.directory).is_dir());

    fs::write(served.base.join("table"), b"").unwrap();
    let closed = served.service().execute_control(&served.unmount(false));
    assert_eq!(closed.unwrap().reply, Reply::Unmounted(served.token));
}

/// Without a flush helper, a `Drain` and an unmount run the configured
/// write-back in a child, which ends at the helpers' deadline: a client that
/// never finishes refuses the call, and a discard still ends the Workspace.
#[test]
fn a_write_back_that_does_not_end_is_refused_at_the_deadline() {
    let served = Served::with("deadline", |_, config| {
        config.write_back = Some(Helper(vec!["/bin/sleep".into(), "30".into()]));
        config.helper_wait = Duration::from_secs(1);
    });
    let started = Instant::now();
    for (request, phase) in [
        (Request::Drain(served.token), "drain"),
        (served.unmount(false), "unmount:flush"),
    ] {
        let refused = served.service().execute_control(&request);
        let Err(Failure::Kernel(failure)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!((failure.code, failure.phase), (ControlCode::Failed, phase));
        assert!(
            failure.detail.contains("did not finish"),
            "{}",
            failure.detail
        );
        assert_eq!(served.phase(), MountPhase::Ready);
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    let closed = served.service().execute_control(&served.unmount(true));
    assert_eq!(closed.unwrap().reply, Reply::Unmounted(served.token));
}

/// The daemon's own file can be gone after a rebuild or an upgrade: the
/// write-back then runs in the daemon, and the unmount passes.
#[test]
fn a_missing_program_does_not_refuse_a_clean_unmount() {
    let served = Served::with("missing", |base, config| {
        config.write_back = Some(Helper(vec![base.join("gone").display().to_string()]));
    });
    let drained = served
        .service()
        .execute_control(&Request::Drain(served.token));
    assert_eq!(drained.unwrap().reply, Reply::Drained(served.token));
    let closed = served.service().execute_control(&served.unmount(false));
    assert_eq!(closed.unwrap().reply, Reply::Unmounted(served.token));
}

/// While a Commit waits for its own flush, a `Drain` and an unmount wait for
/// none: the status says what runs, and the unmount is `Busy` at once, before
/// the Commit can end and leave a held write unasked for.
#[test]
fn nothing_is_asked_for_beside_a_running_commit() {
    let served = Served::new("beside", asking);
    let commit = Request::Commit(CommitControl {
        caller: None,
        token: served.token,
        force: false,
        message: Some("held".into()),
        expected: None,
    });
    std::thread::scope(|scope| {
        let call = scope.spawn(|| served.service().execute_control(&commit));
        let end = Instant::now() + Duration::from_secs(15);
        while !served.base.join("asked").exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        // A second question would make this file again, and wait for `done`.
        fs::remove_file(served.base.join("asked")).unwrap();
        let drained = served
            .service()
            .execute_control(&Request::Drain(served.token));
        let status = served
            .service()
            .execute_control(&Request::Status(served.token));
        let unmounted = served.service().execute_control(&served.unmount(false));
        let asked = served.base.join("asked").exists();
        served.write_back();
        fs::write(served.base.join("done"), b"").unwrap();
        let committed = call.join().unwrap().unwrap().reply;
        assert!(!asked);
        assert_eq!(drained.unwrap().reply, Reply::Drained(served.token));
        let Reply::Status(status) = status.unwrap().reply else {
            panic!("no status");
        };
        assert_eq!(status.activity, Activity::Committing);
        assert!(matches!(
            unmounted,
            Err(Failure::Rejected(ControlCode::Busy, _))
        ));
        assert!(matches!(committed, Reply::Committed(_)), "{committed:?}");
    });
}

/// Keep the Commit's client flush waiting past a successful forced detach.
/// The original generation must remain charged until the Commit gives up.
#[test]
fn force_detaches_before_a_commits_nfs_flush_returns() {
    use layerfs_protocol::daemon::{CommitKnowledge, DetachDisposition, ForcedCleanup};

    let served = Served::new("force-flush", asking);
    let token = served.token;
    served.write_back();
    let service = served.service();
    std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            service.execute_control(&Request::Commit(CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            }))
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !served.base.join("asked").exists() {
            assert!(!call.is_finished() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let revoke = service
            .execute_control(&Request::RevokeForUnmount(token))
            .unwrap();
        assert_eq!(revoke.reply, Reply::Revoked(token, 1));
        let detached = service
            .execute_control(&Request::DetachRevoked(token, 1))
            .unwrap();
        let Reply::ForceUnmounted(done) = detached.reply else {
            panic!("expected confirmed NFS detach");
        };
        assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
        assert_eq!(done.outcome.facts.commit, CommitKnowledge::Unknown);
        assert_eq!(done.outcome.cleanup, ForcedCleanup::Held);
        assert!(fs::read(served.base.join("table")).unwrap().is_empty());
        assert!(!call.is_finished());
        assert_eq!(service.workspaces(), Some(1));
        assert!(service.operation(token).is_err());
        fs::write(served.base.join("done"), b"").unwrap();
        assert!(call.join().unwrap().is_err());
        assert_eq!(service.workspaces(), Some(0));
    });
}
