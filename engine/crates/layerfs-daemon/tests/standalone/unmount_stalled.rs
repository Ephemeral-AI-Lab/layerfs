//! Copied mount namespaces and normal unmount (issues #426, #460).
//!
//! Real kernel mount, staging, hook-free. After Attach, `unshare -m` makes a
//! second mount namespace that holds a copy of the Workspace mount, the way an
//! engine or VM agent outside a Sandbox can. The daemon's plain detach then
//! succeeds in its own namespace while the superblock lives on in the copy.
//! Removing the private mount directory before joining detaches the copy too,
//! ending the connection without an abort. If removal is denied, the bounded
//! drain fallback issues a single abort and finishes the unmount cleanly.
//!
//! The safety rule of `support/fusectl.rs` binds this file: nothing here
//! writes under `/sys/fs/fuse/connections` or reads another connection.
#![cfg(target_os = "linux")]
#[path = "../support/kernel/directory_remove.rs"]
mod directory_remove;
#[allow(dead_code)]
#[path = "../support/kernel/fusectl.rs"]
mod fusectl;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
use layerfs_protocol::daemon::{Reply, Request, UnmountControl};
use mounted::{mount_entry, until};
use rig::{root, Rig};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

/// Every bounded readiness or completion observation of the test.
const WAIT: Duration = Duration::from_secs(5);
const DRAIN_WAIT: Duration = Duration::from_millis(400);

const COPY: &str = r#"echo held
n=0
while read word; do
  [ "$word" = probe ] || exit 0
  n=$((n + 1))
  if out=$(stat "$1/stall-probe-$n" 2>&1); then echo ok; else echo "$out"; fi
done"#;

struct Copy {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}
impl Copy {
    fn spawn(mount: &Path) -> Self {
        let mut child = Command::new("unshare")
            .args(["-m", "--propagation", "private", "sh", "-c", COPY, "copy"])
            .arg(mount)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap_or_default()).is_err() {
                    break;
                }
            }
        });
        let mut copy = Self {
            child,
            stdin,
            lines,
        };
        assert_eq!(copy.line(), "held");
        copy
    }
    fn line(&mut self) -> String {
        self.lines
            .recv_timeout(WAIT)
            .expect("the copy answered within its wait")
    }
    fn ask(&mut self, word: &str) -> String {
        writeln!(self.stdin, "{word}").unwrap();
        self.line()
    }
    fn leave(&mut self) -> bool {
        let _ = writeln!(self.stdin, "exit");
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }
}
impl Drop for Copy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_normal_unmount_retires_a_copied_mount_before_join_without_abort() {
    fusectl::mount();
    let rig = Rig::new("stalled-join");
    let ready = rig.mount(1);
    let token = ready.token;
    assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
    let connection = fusectl::own(&ready);
    let mut copy = Copy::spawn(root(&ready));

    // The directory removal retires the copied mount before the join barrier.
    let done = match rig.harness.try_unmount(token) {
        Ok(done) => done,
        Err(failure) => panic!("normal unmount of a copied mount: {failure:?}"),
    };
    println!("STALLED plain unmount={:?}", done.reply);
    assert_eq!(done.reply, Reply::Unmounted(token));
    let drained = done.kernel.as_ref().expect("drain receipt");
    assert!(drained.forced.is_none(), "unexpected abort: {drained:?}");
    assert!(drained.clean(), "{drained:?}");
    assert!(
        mount_entry(&ready.directory).is_none(),
        "the daemon's mount row remains"
    );
    assert!(
        !Path::new(&ready.directory).exists(),
        "mount directory left behind"
    );

    // The removed directory took the copy's mount with it: the connection ends
    // while the copy still runs, and the copy finds nothing there.
    until("own connection entry removed", || !connection.exists());
    let answer = copy.ask("probe");
    assert!(
        answer.contains("No such file or directory"),
        "copy's call answered {answer:?}"
    );
    assert!(copy.leave(), "the copy did not exit by itself");
    println!("COPY connection=absent_while_copy_ran probe={answer:?}");
    drop(copy);
    rig.finish();
}

#[test]
fn a_stalled_unmount_of_a_workspace_broken_before_revoke_ends_it() {
    fusectl::mount();
    let rig = Rig::with_drain_wait("stalled-later-failure", DRAIN_WAIT);
    let ready = rig.mount(1);
    let token = ready.token;
    let mut copy = Copy::spawn(root(&ready));
    let operation = rig.harness.service.operation(token).unwrap();
    let owner = operation.overlay().clone();
    let route = operation.workspace().route();
    // A failed owner job poisons only this Workspace's connection.
    assert!(thread::spawn(move || {
        owner.call::<(), _>(
            route,
            layerfs_store_service::ServiceClass::General,
            None,
            |_| panic!("staged owner failure before Revoke"),
        )
    })
    .join()
    .unwrap()
    .is_err());
    drop(operation);
    let service = rig.harness.service.clone();
    let result = thread::spawn(move || {
        directory_remove::deny();
        service.execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
    })
    .join()
    .unwrap();
    let again = rig.harness.try_force(token, false);
    assert!(copy.leave());
    drop(copy);
    rig.harness.stop_retained();
    drop(rig.store);
    rig.fixture.cleanup();
    // #469: the panic broke the Workspace, whose kernel references go
    // with its file, so the discarding unmount ends it; nothing is left
    // to force.
    let Ok(done) = result else {
        panic!("expected the broken Workspace to end: {result:?}");
    };
    assert_eq!(done.reply, Reply::Unmounted(token));
    assert!(again.is_err(), "{again:?}");
}

#[test]
fn a_failed_directory_removal_survives_the_successful_abort_fallback() {
    fusectl::mount();
    let rig = Rig::with_drain_wait("stalled-removal-error", DRAIN_WAIT);
    let ready = rig.mount(1);
    let token = ready.token;
    let connection = fusectl::own(&ready);
    let mut copy = Copy::spawn(root(&ready));
    let service = rig.harness.service.clone();
    let done = thread::spawn(move || {
        directory_remove::deny();
        service.execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
    })
    .join()
    .unwrap()
    .unwrap();
    assert_eq!(done.reply, Reply::Unmounted(token));
    let drained = done.kernel.as_ref().expect("drain receipt");
    assert_eq!(
        drained.removed.as_ref().unwrap_err().raw_os_error(),
        Some(nix::libc::EACCES)
    );
    assert!(!drained.clean());
    assert_eq!(
        drained.forced.unwrap().abort,
        Some(layerfs_fuse::mount::AbortWrite::Written)
    );
    assert_eq!(drained.work.active, 0);
    assert_eq!(drained.work.retained, 0);
    assert!(Path::new(&ready.directory).exists());
    assert!(copy.leave());
    drop(copy);
    until("own connection entry removed", || !connection.exists());
    rig.finish();
}
