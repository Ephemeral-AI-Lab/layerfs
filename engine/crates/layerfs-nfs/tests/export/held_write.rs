//! An NFS client may hold a write a program has finished until the file is
//! closed. Drain asks for those writes. Unmount discards them.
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
use layerfs_protocol::daemon::{Activity, CommitControl, WorkspaceToken};
use layerfs_protocol::daemon::{ControlCode, ReadyMount, Reply, Request};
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
            force: shell(format!(": > {}", table.display())),
            flush: None,
        };
        let mut config = ExportServingConfig::new(base.join("mounts"), 501, 20, mounter);
        config.mount_table = Some(table);
        change(&base, &mut config);
        let service = rig.service(Arc::new(ExportServing::start(config)));
        let bound = service.execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([71; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
        });
        let Reply::Bound { token, .. } = bound.unwrap().reply else {
            panic!("no binding");
        };
        let Reply::Ready(ready) = service
            .execute_control(&Request::attach(token))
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

    /// Runs `operation` while the client holds the write, which it sends when
    /// (and only if) the flush helper asks. Answers whether it was asked.
    fn while_held<T: Send>(&self, operation: impl FnOnce() -> T + Send) -> (T, bool) {
        std::thread::scope(|scope| {
            let call = scope.spawn(operation);
            let end = Instant::now() + Duration::from_secs(30);
            while !self.base.join("asked").exists() && !call.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            let asked = self.base.join("asked").exists();
            if asked {
                self.write_back();
                fs::write(self.base.join("done"), b"").unwrap();
            }
            (call.join().unwrap(), asked)
        })
    }

    fn close(&self) {
        let closed = self.service().unmount(self.token).unwrap();
        assert!(matches!(closed.reply, Reply::ForceUnmounted(done) if done.token == self.token));
    }

    fn mounted(&self) -> bool {
        let status = self.service().execute_control(&Request::Status(self.token));
        match status.unwrap().reply {
            Reply::Status(status) => status.kernel.expect("kernel block").mounted,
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
fn a_drain_brings_in_a_write_the_client_still_held() {
    let served = Served::new("drain", asking);
    let (answer, asked) = served.while_held(|| {
        served
            .service()
            .execute_control(&Request::Drain(served.token))
    });
    assert_eq!(answer.unwrap().reply, Reply::Drained(served.token));
    assert!(asked, "a Drain asks the client");
    let status = served
        .service()
        .execute_control(&Request::Status(served.token));
    let Reply::Status(status) = status.unwrap().reply else {
        panic!("no status");
    };
    assert!(status.local.unwrap().dirty_inodes > 0);
}

#[test]
fn a_forced_unmount_does_not_request_held_writes() {
    let served = Served::new("unasked", asking);
    served.write_back();
    let ((), asked) = served.while_held(|| served.close());
    assert!(!asked);
}

#[test]
fn failed_flush_refuses_drain_but_force_closes_the_listed_mount() {
    let served = Served::new("failed", |_| shell("echo no answer >&2; exit 1".into()));
    let refused = served
        .service()
        .execute_control(&Request::Drain(served.token));
    let Err(Failure::Kernel(failure)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        (failure.code, failure.phase),
        (ControlCode::Failed, "drain"),
        "{}",
        failure.detail
    );
    assert!(served.mounted());
    assert!(Path::new(&served.ready.directory).is_dir());
    served.close();
}

/// The configured write-back child is subject to the helper deadline.
#[test]
fn a_write_back_that_does_not_end_is_refused_at_the_deadline() {
    let served = Served::with("deadline", |_, config| {
        config.write_back = Some(Helper(vec!["/bin/sleep".into(), "30".into()]));
        config.helper_wait = Duration::from_secs(1);
    });
    let started = Instant::now();
    let refused = served
        .service()
        .execute_control(&Request::Drain(served.token));
    let Err(Failure::Kernel(failure)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        (failure.code, failure.phase),
        (ControlCode::Failed, "drain")
    );
    assert!(
        failure.detail.contains("did not finish"),
        "{}",
        failure.detail
    );
    assert!(served.mounted());
    assert!(started.elapsed() < Duration::from_secs(20));
    served.close();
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
    served.close();
}

/// A Drain during a Commit leaves the ongoing flush to the Commit.
#[test]
fn nothing_is_asked_for_beside_a_running_commit() {
    let served = Served::new("beside", asking);
    let commit = Request::Commit(
        CommitControl {
            caller: None,
            token: served.token,
            force: false,
            message: Some("held".into()),
            expected: None,
        },
        None,
    );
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
        assert!(
            matches!(
                committed,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                }
            ),
            "{committed:?}"
        );
    });
}

/// Keep the Commit's client flush waiting past a successful forced detach.
/// The original generation must remain charged until the Commit gives up.
#[test]
fn force_detaches_before_a_commits_nfs_flush_returns() {
    use layerfs_protocol::daemon::{CommitKnowledge, ForcedCleanup};

    let served = Served::new("force-flush", asking);
    let token = served.token;
    served.write_back();
    let service = served.service();
    std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            service.execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                },
                None,
            ))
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
        assert_eq!(done.commit, CommitKnowledge::Unknown);
        assert_eq!(done.cleanup, ForcedCleanup::Held);
        assert!(fs::read(served.base.join("table")).unwrap().is_empty());
        assert!(!call.is_finished());
        assert_eq!(service.workspaces(), Some(1));
        assert!(service.operation(token).is_err());
        fs::write(served.base.join("done"), b"").unwrap();
        assert!(call.join().unwrap().is_err());
        assert_eq!(service.workspaces(), Some(0));
    });
}
