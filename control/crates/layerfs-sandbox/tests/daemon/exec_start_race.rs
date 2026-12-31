//! A cancel that comes before the command runs (layerfs-project#113, the
//! start race): its record has no stop handle yet, so the cancel is
//! answered `cancelled` (SIGKILL) and only marked; the owner, told the
//! handle once the command runs, is refused as interrupted and ends it.
//! Never `ended` for a command that goes on to run.
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::settle::{cancel, Outcome};
use layerfs_sandbox::record::exec::{self, ExecRecord, Running};
use layerfs_sandbox::Stop;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

const WORKSPACE: &str = "ab12";

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-start-race-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn handles() -> [Stop; 2] {
    [
        Stop::Cgroup {
            path: PathBuf::from("/sys/fs/cgroup/layerfs/exec-e1"),
        },
        Stop::Group {
            pgid: 4242,
            leader: LocalProcess {
                pid: 4242,
                start: 7,
                boot: None,
            },
        },
    ]
}

#[test]
fn a_cancel_before_the_command_runs_is_answered_cancelled_and_its_owner_ends_it() {
    let dir = folder("local");
    let id = ExecId::parse("e1").unwrap();
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    let running = Running::start(&dir, "s1", &made).unwrap();
    let file = exec::file(&dir, WORKSPACE, "e1");
    // the window: recorded, not yet running, so no stop handle
    assert_eq!(exec::read(&file).unwrap().unwrap().stop, None);
    let answer = cancel(&dir, "s1", &file, Duration::from_secs(5)).unwrap();
    assert_eq!(answer, Outcome::Cancelled("SIGKILL"));
    assert!(exec::read(&file).unwrap().unwrap().cancel.is_some());
    // the command now runs: its owner is refused the handle and ends it
    let refused = running.spawned(&handles()[0]).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Interrupted);
    assert_eq!(exec::read(&file).unwrap().unwrap().stop, None);
    assert!(running.end().unwrap());
    assert!(exec::read(&file).unwrap().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_cancel_before_registration_is_consumed_by_start() {
    let dir = folder("unregistered");
    let id = ExecId::parse("early").unwrap();
    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let answer = cancel(&dir, "s1", &file, Duration::ZERO).unwrap();
    assert_eq!(answer, Outcome::Ended);
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    let running = Running::start(&dir, "s1", &made).unwrap();
    assert_eq!(
        running.spawned(&handles()[0]).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert!(running.end().unwrap());
    // The mark is consumed, so immediate reuse is an independent command.
    let running = Running::start(&dir, "s1", &made).unwrap();
    running.spawned(&handles()[0]).unwrap();
    assert!(!running.end().unwrap());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A close takes no lock: this one is held throughout every other round, as by
/// a caller that stands still. A starting command that its close did not end is
/// refused.
#[test]
fn a_close_ends_or_refuses_a_command_that_starts_beside_it() {
    use layerfs_sandbox::exec::settle::cancel_all;
    use std::os::unix::process::CommandExt;
    let dir = folder("close");
    for round in 0..200 {
        let workspace = format!("{round:04x}");
        let id = ExecId::parse("e1").unwrap();
        let made = ExecRecord::new(&id, &workspace, ("/w/1", None));
        let running = Running::start(&dir, "s1", &made).unwrap();
        let mut command = std::process::Command::new("/bin/sleep");
        let mut child = command.arg("60").process_group(0).spawn().unwrap();
        let (pgid, leader) = (child.id(), LocalProcess::observe(child.id()).unwrap());
        let stop = Stop::Group { pgid, leader };
        if round % 2 == 0 {
            running.spawned(&stop).unwrap();
            let _held = layerfs_sandbox::record::lock_in(&dir, "s1").unwrap();
            cancel_all(&dir, Some(&workspace)).unwrap();
        }
        let ready = std::sync::Barrier::new(2);
        let told = std::thread::scope(|scope| {
            scope.spawn(|| {
                ready.wait();
                cancel_all(&dir, Some(&workspace)).unwrap();
            });
            ready.wait();
            for _ in 0..round * 50 {
                std::hint::spin_loop();
            }
            running.spawned(&stop)
        });
        let ended = !layerfs_sandbox::cancel::running(&stop).unwrap();
        let _ = child.kill();
        child.wait().unwrap();
        assert!(ended || told.is_err(), "round {round}: it runs on");
        // refused or not, its handle was recorded before the mark was looked for
        let recorded = exec::read(&exec::file(&dir, &workspace, "e1")).unwrap();
        assert_eq!(recorded.unwrap().stop, Some(stop), "round {round}");
        assert!(running.end().unwrap(), "its caller hears it was cancelled");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// An unmount takes the Workspace's folder away, records and mark together, and
/// may do so before the caller of a command it ended looks.
#[test]
fn a_caller_hears_cancelled_also_when_its_workspace_is_gone() {
    let dir = folder("gone");
    let id = ExecId::parse("e1").unwrap();
    for gone in [false, true] {
        let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
        let running = Running::start(&dir, "s1", &made).unwrap();
        layerfs_sandbox::exec::settle::cancel_all(&dir, Some(WORKSPACE)).unwrap();
        let file = exec::file(&dir, WORKSPACE, "e1");
        let workspace = file.parent().unwrap().parent().unwrap();
        if gone {
            std::fs::remove_dir_all(workspace).unwrap();
        }
        assert!(running.end().unwrap(), "gone: {gone}");
        // what ends one command leaves the folder, and its mark, in place
        assert_eq!(workspace.exists(), !gone);
        let _ = std::fs::remove_dir_all(workspace);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A forced removal takes no lock. A command held up as it starts does not go on
/// in a Sandbox that was made under the same name meanwhile, which has no mark.
#[test]
fn a_command_does_not_start_in_a_sandbox_made_anew() {
    let dir = folder("anew");
    let id = ExecId::parse("e1").unwrap();
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    for anew in [false, true] {
        std::fs::create_dir_all(&dir).unwrap();
        let started = Running::start_checked(&dir, "s1", &made, || {
            std::fs::remove_dir_all(&dir).unwrap();
            if anew {
                std::fs::create_dir(&dir).unwrap();
                layerfs_sandbox::record::lock_in(&dir, "s1").unwrap();
            }
            Ok(())
        });
        let refused = started.err().expect("it is refused");
        assert_eq!(refused.code, "NoSuchSandbox");
        // nothing of it is left there
        assert_eq!(dir.exists(), anew);
        assert!(!dir.join("workspace").exists());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn expired_pending_cancel_does_not_affect_id_reuse_or_other_workspaces() {
    let dir = folder("expired");
    let id = ExecId::parse("reuse").unwrap();
    let file = exec::file(&dir, WORKSPACE, id.as_str());
    cancel(&dir, "s1", &file, Duration::ZERO).unwrap();
    let other = ExecRecord::new(&id, "other", ("/w/2", None));
    let running = Running::start(&dir, "s1", &other).unwrap();
    running.spawned(&handles()[0]).unwrap();
    assert!(!running.end().unwrap());
    layerfs_home::disk::write_entity(
        &file.with_extension("cancel"),
        &layerfs_protocol::sdk::SdkValue::map([(
            "expires",
            layerfs_protocol::sdk::SdkValue::Int(1),
        )]),
    )
    .unwrap();
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    let running = Running::start(&dir, "s1", &made).unwrap();
    running.spawned(&handles()[0]).unwrap();
    assert!(!running.end().unwrap());
    assert!(!file.with_extension("cancel").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_detached_exec_record_is_cancelled_settled_and_reaped_when_descendant_ends() {
    use layerfs_sandbox::exec::settle::settle;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let dir = folder("detached");
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exec sleep 10"])
        .process_group(0)
        .spawn()
        .unwrap();
    let leader = LocalProcess::observe(child.id()).unwrap();
    let stop = Stop::Group {
        pgid: child.id(),
        leader,
    };

    let id = ExecId::parse("bg-1").unwrap();
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    let running = Running::start(&dir, "s1", &made).unwrap();
    running.spawned(&stop).unwrap();
    assert!(!running.finish(true).unwrap());

    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let stored = exec::read(&file).unwrap().expect("detached record kept");
    assert!(stored.detached);
    assert_eq!(exec::running(&dir, None).unwrap().len(), 1);

    // Without force, settle refuses Busy while the detached descendant still runs.
    let busy = settle(&dir, "s1", false).unwrap_err();
    assert_eq!(busy.code, "Busy");

    // Cancel ends the background descendant and removes the detached record.
    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    let outcome = cancel(&dir, "s1", &file, Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Outcome::Cancelled("SIGTERM"));
    reaper.join().unwrap();
    assert!(exec::read(&file).unwrap().is_none());
    assert!(exec::running(&dir, None).unwrap().is_empty());

    // A detached record whose descendant already exited is reaped cleanly by settle(force=false).
    let mut done = Command::new("/bin/sh")
        .args(["-c", "true"])
        .process_group(0)
        .spawn()
        .unwrap();
    let done_leader = LocalProcess::observe(done.id()).unwrap();
    let done_stop = Stop::Group {
        pgid: done.id(),
        leader: done_leader,
    };
    done.wait().unwrap();

    let id2 = ExecId::parse("bg-2").unwrap();
    let made2 = ExecRecord::new(&id2, WORKSPACE, ("/w/1", None));
    let running2 = Running::start(&dir, "s1", &made2).unwrap();
    running2.spawned(&done_stop).unwrap();
    assert!(!running2.finish(true).unwrap());
    let file2 = exec::file(&dir, WORKSPACE, id2.as_str());
    assert!(exec::read(&file2).unwrap().unwrap().detached);
    assert!(exec::running(&dir, None).unwrap().is_empty());

    settle(&dir, "s1", false).unwrap();
    assert!(exec::read(&file2).unwrap().is_none());

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_claimed_detached_record_blocks_reuse_and_preserves_cas_across_concurrent_cancel() {
    use layerfs_sandbox::exec::settle::{claim, settle};
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    // a Sandbox folder two levels below the scratch folder: the log line of
    // a stale record's end is written beside the grandparent of its folder
    let scratch = folder("claimed-detached");
    let dir = scratch.join("home/sandbox/s1");
    std::fs::create_dir_all(&dir).unwrap();

    // Scenario A: local empty process group + claimed record blocks id reuse and
    // premature unforced settle, and recovers through stale cleanup if the canceller dies.
    let mut done = Command::new("/bin/sh")
        .args(["-c", "true"])
        .process_group(0)
        .spawn()
        .unwrap();
    let done_leader = LocalProcess::observe(done.id()).unwrap();
    let done_stop = Stop::Group {
        pgid: done.id(),
        leader: done_leader,
    };
    done.wait().unwrap();

    let id = ExecId::parse("claim-local").unwrap();
    let made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    let running = Running::start(&dir, "s1", &made).unwrap();
    running.spawned(&done_stop).unwrap();
    assert!(!running.finish(true).unwrap());

    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let stored = exec::read(&file).unwrap().expect("detached record kept");
    assert!(stored.detached);
    assert!(!stored.active());

    let claimed = claim(&file, &stored).unwrap();
    assert!(!claimed.detached, "claim must clear detached");
    assert!(claimed.owned(), "claimed record must be owned by canceller");

    let reuse = Running::start(&dir, "s1", &made)
        .err()
        .expect("reuse must be refused Exists");
    assert_eq!(reuse.code, "Exists");
    let busy = settle(&dir, "s1", false).unwrap_err();
    assert_eq!(busy.code, "Busy");

    // Simulate the canceller crashing while holding the claim.
    let mut crashed = claimed.clone();
    crashed.owner = dead_owner();
    layerfs_home::disk::write_entity(&file, &crashed.encode()).unwrap();
    assert!(!crashed.owned());
    settle(&dir, "s1", false).unwrap();
    assert!(exec::read(&file).unwrap().is_none());
    let restarted = Running::start(&dir, "s1", &made).unwrap();
    assert!(!restarted.end().unwrap());

    std::fs::remove_dir_all(scratch).unwrap();
}

fn dead_owner() -> layerfs_protocol::sdk::SdkValue {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    layerfs_protocol::sdk::SdkValue::map([
        (
            "pid",
            layerfs_protocol::sdk::SdkValue::Int(i64::from(me.pid)),
        ),
        ("pid_start", layerfs_protocol::sdk::SdkValue::text("1")),
        (
            "pid_boot",
            layerfs_protocol::sdk::SdkValue::text(format!("{:032x}", me.boot.unwrap_or(0))),
        ),
    ])
}

#[test]
fn settle_recheck_does_not_treat_newly_detached_record_as_stale() {
    use layerfs_sandbox::exec::settle::settle;
    use layerfs_sandbox::record::lock_in;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let dir = folder("settle-toctou");
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exec sleep 10"])
        .process_group(0)
        .spawn()
        .unwrap();
    let leader = LocalProcess::observe(child.id()).unwrap();
    let stop = Stop::Group {
        pgid: child.id(),
        leader,
    };

    let id = ExecId::parse("toctou-1").unwrap();
    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let mut record = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    record.stop = Some(stop.clone());
    record.owner = dead_owner();
    record.detached = false;
    assert!(!record.owned());
    layerfs_home::disk::write_entity(&file, &record.encode()).unwrap();

    // Hold the Sandbox lock so settle() reads the non-detached dead-owner record
    // unlocked in listed(), then waits on lock_in() while we flip it to detached: true.
    let guard = lock_in(&dir, "s1").unwrap();
    let dir_bg = dir.clone();
    let handle = std::thread::spawn(move || settle(&dir_bg, "s1", false));
    std::thread::sleep(Duration::from_millis(50));
    record.detached = true;
    layerfs_home::disk::write_entity(&file, &record.encode()).unwrap();
    drop(guard);

    let err = handle
        .join()
        .unwrap()
        .expect_err("unforced settle must refuse Busy, not SIGKILL newly detached record");
    assert_eq!(err.code, "Busy");
    assert!(
        layerfs_sandbox::cancel::running(&stop).unwrap(),
        "background child must stay alive when settle rechecks detached record"
    );
    assert!(exec::read(&file).unwrap().is_some_and(|r| r.detached));

    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    let outcome = cancel(&dir, "s1", &file, Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Outcome::Cancelled("SIGTERM"));
    reaper.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
