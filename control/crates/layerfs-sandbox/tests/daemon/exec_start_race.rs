//! A cancel that comes before the command runs (layerfs-project#113, the
//! start race): its record has no stop handle yet, so the cancel is
//! answered `cancelled` (SIGKILL) and only marked; the owner, told the
//! handle once the command runs, is refused as interrupted and ends it.
//! Never `ended` for a command that goes on to run.
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::settle::{cancel, unreached, Outcome};
use layerfs_sandbox::record::exec::{self, ExecRecord, Route, Running};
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
    for (route, handle) in [Route::Local, Route::Machine("lima".into())]
        .into_iter()
        .zip(handles())
    {
        let dir = folder(&format!("{route:?}").replace(['(', ')', '"'], ""));
        let id = ExecId::parse("e1").unwrap();
        let mut made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
        made.route = route.clone();
        let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
        let file = exec::file(&dir, WORKSPACE, "e1");
        // the window: recorded, not yet running, so no stop handle
        assert_eq!(exec::read(&file).unwrap().unwrap().stop, None);
        let mut asked = 0;
        let mut remote = |_: &ExecRecord, _: Duration| {
            asked += 1;
            Outcome::Unknown
        };
        let answer = cancel(&dir, "s1", &file, Duration::from_secs(5), &mut remote).unwrap();
        assert_eq!(answer, Outcome::Cancelled("SIGKILL"), "{route:?}");
        assert_eq!(asked, 0, "{route:?}: nothing runs yet to signal");
        let marked = exec::read(&file).unwrap().unwrap();
        assert!(marked.cancel.is_some(), "{route:?}: the cancel is marked");
        // the command now runs: its owner is refused the handle and ends it
        let refused = running.spawned(&handle).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Interrupted, "{route:?}");
        assert_eq!(exec::read(&file).unwrap().unwrap().stop, None);
        assert!(running.end().unwrap(), "{route:?}: ends as cancelled");
        assert!(exec::read(&file).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_command_told_its_handle_first_is_cancelled_through_it() {
    let dir = folder("told");
    let id = ExecId::parse("e2").unwrap();
    let mut made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    made.route = Route::Machine("lima".into());
    let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
    let [handle, _] = handles();
    running.spawned(&handle).unwrap();
    let file = exec::file(&dir, WORKSPACE, "e2");
    assert_eq!(exec::read(&file).unwrap().unwrap().stop, Some(handle));
    let mut asked = Vec::new();
    let mut remote = |found: &ExecRecord, grace: Duration| {
        asked.push((found.stop.clone(), grace));
        Outcome::Cancelled("SIGTERM")
    };
    let answer = cancel(&dir, "s1", &file, Duration::from_secs(3), &mut remote).unwrap();
    assert_eq!(answer, Outcome::Cancelled("SIGTERM"));
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].1, Duration::from_secs(3));
    assert!(running.end().unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_cancel_before_registration_is_consumed_by_start_on_each_record_route() {
    for route in [Route::Local, Route::Machine("lima".into())] {
        let dir = folder(&format!("unregistered-{route:?}").replace(['(', ')', '"'], ""));
        let id = ExecId::parse("early").unwrap();
        let file = exec::file(&dir, WORKSPACE, id.as_str());
        let answer = cancel(&dir, "s1", &file, Duration::ZERO, &mut unreached).unwrap();
        assert_eq!(answer, Outcome::Ended);
        let mut made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
        made.route = route;
        let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
        assert_eq!(
            running.spawned(&handles()[0]).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert!(running.end().unwrap());
        // The mark is consumed, so immediate reuse is an independent command.
        let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
        running.spawned(&handles()[0]).unwrap();
        assert!(!running.end().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn expired_pending_cancel_does_not_affect_id_reuse_or_other_workspaces() {
    let dir = folder("expired");
    let id = ExecId::parse("reuse").unwrap();
    let file = exec::file(&dir, WORKSPACE, id.as_str());
    cancel(&dir, "s1", &file, Duration::ZERO, &mut unreached).unwrap();
    let other = ExecRecord::new(&id, "other", ("/w/2", None));
    let running = Running::start(&dir, "s1", &other, &mut unreached).unwrap();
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
    let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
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
    let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
    running.spawned(&stop).unwrap();
    assert!(!running.finish(true).unwrap());

    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let stored = exec::read(&file).unwrap().expect("detached record kept");
    assert!(stored.detached);
    assert_eq!(exec::running(&dir).unwrap().len(), 1);

    // Without force, settle refuses Busy while the detached descendant still runs.
    let busy = settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap_err();
    assert_eq!(busy.code, "Busy");

    // Cancel ends the background descendant and removes the detached record.
    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    let outcome = cancel(&dir, "s1", &file, Duration::from_secs(5), &mut unreached).unwrap();
    assert_eq!(outcome, Outcome::Cancelled("SIGTERM"));
    reaper.join().unwrap();
    assert!(exec::read(&file).unwrap().is_none());
    assert!(exec::running(&dir).unwrap().is_empty());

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
    let running2 = Running::start(&dir, "s1", &made2, &mut unreached).unwrap();
    running2.spawned(&done_stop).unwrap();
    assert!(!running2.finish(true).unwrap());
    let file2 = exec::file(&dir, WORKSPACE, id2.as_str());
    assert!(exec::read(&file2).unwrap().unwrap().detached);
    assert!(exec::running(&dir).unwrap().is_empty());

    settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap();
    assert!(exec::read(&file2).unwrap().is_none());

    // A detached record on a machine route stays listed in `running` and refuses unforced
    // settle as Busy until cancel/force confirms its end on the worker.
    let id3 = ExecId::parse("bg-remote").unwrap();
    let mut made3 = ExecRecord::new(&id3, WORKSPACE, ("/w/1", None));
    made3.route = exec::Route::Machine("lima".into());
    let running3 = Running::start(&dir, "s1", &made3, &mut unreached).unwrap();
    running3
        .spawned(&Stop::Cgroup {
            path: "/sys/fs/cgroup/layerfs/sb/exec".into(),
        })
        .unwrap();
    assert!(!running3.finish(true).unwrap());
    let file3 = exec::file(&dir, WORKSPACE, id3.as_str());
    assert_eq!(exec::running(&dir).unwrap().len(), 1);
    let busy3 = settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap_err();
    assert_eq!(busy3.code, "Busy");
    let mut confirmed = |_: &ExecRecord, _: Duration| Outcome::Ended;
    assert_eq!(
        cancel(&dir, "s1", &file3, Duration::from_secs(5), &mut confirmed).unwrap(),
        Outcome::Ended
    );
    assert!(exec::read(&file3).unwrap().is_none());
    assert!(exec::running(&dir).unwrap().is_empty());

    // A detached record whose cancel was already stamped (e.g., an unconfirmed
    // worker cancel racing with root exit) still keeps `detached: true` in
    // finish(true) so subsequent cancel/unmount retains custody.
    let id4 = ExecId::parse("bg-raced-cancel").unwrap();
    let mut made4 = ExecRecord::new(&id4, WORKSPACE, ("/w/1", None));
    made4.route = exec::Route::Machine("lima".into());
    let running4 = Running::start(&dir, "s1", &made4, &mut unreached).unwrap();
    running4
        .spawned(&Stop::Cgroup {
            path: "/sys/fs/cgroup/layerfs/sb/exec".into(),
        })
        .unwrap();
    let file4 = exec::file(&dir, WORKSPACE, id4.as_str());
    let mut unconfirmed = |_: &ExecRecord, _: Duration| Outcome::Unknown;
    assert_eq!(
        cancel(&dir, "s1", &file4, Duration::from_secs(1), &mut unconfirmed).unwrap(),
        Outcome::Unknown
    );
    assert!(running4.finish(true).unwrap());
    let kept4 = exec::read(&file4)
        .unwrap()
        .expect("raced cancel must keep detached record");
    assert!(kept4.detached);
    assert_eq!(
        cancel(&dir, "s1", &file4, Duration::from_secs(5), &mut confirmed).unwrap(),
        Outcome::Ended
    );
    assert!(exec::read(&file4).unwrap().is_none());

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
    let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
    running.spawned(&done_stop).unwrap();
    assert!(!running.finish(true).unwrap());

    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let stored = exec::read(&file).unwrap().expect("detached record kept");
    assert!(stored.detached);
    assert!(!stored.active());

    let claimed = claim(&file, &stored).unwrap();
    assert!(!claimed.detached, "claim must clear detached");
    assert!(claimed.owned(), "claimed record must be owned by canceller");

    let reuse = Running::start(&dir, "s1", &made, &mut unreached)
        .err()
        .expect("reuse must be refused Exists");
    assert_eq!(reuse.code, "Exists");
    let busy = settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap_err();
    assert_eq!(busy.code, "Busy");

    // Simulate the canceller crashing while holding the claim.
    let mut crashed = claimed.clone();
    crashed.owner = dead_owner();
    layerfs_home::disk::write_entity(&file, &crashed.encode()).unwrap();
    assert!(!crashed.owned());
    settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap();
    assert!(exec::read(&file).unwrap().is_none());
    let restarted = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
    assert!(!restarted.end().unwrap());

    // Scenario B: inside detached_cancel's unlocked remote callback window,
    // id reuse is blocked, unforced settle refuses Busy, a concurrent cancel does not
    // overwrite the cancel timestamp / break CAS, Unknown restores detached: true,
    // and Ended removes the record cleanly.
    let id_remote = ExecId::parse("claim-remote").unwrap();
    let mut made_remote = ExecRecord::new(&id_remote, WORKSPACE, ("/w/1", None));
    made_remote.route = Route::Machine("lima".into());
    let running_remote = Running::start(&dir, "s1", &made_remote, &mut unreached).unwrap();
    running_remote
        .spawned(&Stop::Cgroup {
            path: "/sys/fs/cgroup/layerfs/sb/exec-claim-remote".into(),
        })
        .unwrap();
    assert!(!running_remote.finish(true).unwrap());

    let file_remote = exec::file(&dir, WORKSPACE, id_remote.as_str());
    let original = exec::read(&file_remote).unwrap().unwrap();
    assert!(original.detached);

    for expected in [Outcome::Unknown, Outcome::Ended] {
        let mut saw_callback = false;
        let mut remote = |_: &ExecRecord, _: Duration| {
            saw_callback = true;
            let during = exec::read(&file_remote)
                .unwrap()
                .expect("claimed record must remain on disk during callback");
            assert!(!during.detached);
            assert!(during.owned());
            assert!(during.cancel.is_some());

            let reuse = Running::start(&dir, "s1", &made_remote, &mut unreached)
                .err()
                .expect("reuse must be refused Exists");
            assert_eq!(reuse.code, "Exists");
            let busy = settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap_err();
            assert_eq!(busy.code, "Busy");

            let mut inner_calls = 0;
            let mut inner_remote = |_: &ExecRecord, _: Duration| {
                inner_calls += 1;
                Outcome::Unknown
            };
            let inner = cancel(
                &dir,
                "s1",
                &file_remote,
                Duration::from_secs(1),
                &mut inner_remote,
            )
            .unwrap();
            assert_eq!(inner, Outcome::Unknown);
            assert_eq!(inner_calls, 1);

            let after_inner = exec::read(&file_remote).unwrap().unwrap();
            assert_eq!(
                after_inner, during,
                "concurrent cancel must not overwrite claimed record or break CAS"
            );
            expected
        };
        let out = cancel(
            &dir,
            "s1",
            &file_remote,
            Duration::from_secs(5),
            &mut remote,
        )
        .unwrap();
        assert!(saw_callback);
        assert_eq!(out, expected);
        match expected {
            Outcome::Unknown => {
                assert_eq!(
                    exec::read(&file_remote).unwrap().as_ref(),
                    Some(&original),
                    "Unknown must restore original detached record"
                );
            }
            Outcome::Ended => {
                assert!(
                    exec::read(&file_remote).unwrap().is_none(),
                    "Ended must remove record without CAS mismatch leak"
                );
            }
            Outcome::Cancelled(_) => unreachable!(),
        }
    }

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
    let handle =
        std::thread::spawn(move || settle(&dir_bg, "s1", Some(WORKSPACE), false, &mut unreached));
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
    let outcome = cancel(&dir, "s1", &file, Duration::from_secs(5), &mut unreached).unwrap();
    assert_eq!(outcome, Outcome::Cancelled("SIGTERM"));
    reaper.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_claimed_detached_machine_record_without_stop_does_not_report_sigkill_on_concurrent_cancel() {
    use layerfs_sandbox::exec::settle::settle;

    let dir = folder("claim-remote-no-stop");
    let id = ExecId::parse("claim-no-stop").unwrap();
    let mut made = ExecRecord::new(&id, WORKSPACE, ("/w/1", None));
    made.route = Route::Machine("lima".into());
    let running = Running::start(&dir, "s1", &made, &mut unreached).unwrap();
    assert!(!running.finish(true).unwrap());

    let file = exec::file(&dir, WORKSPACE, id.as_str());
    let original = exec::read(&file).unwrap().unwrap();
    assert!(original.detached);
    assert!(original.stop.is_none());

    let mut outer_calls = 0;
    let mut outer_remote = |_: &ExecRecord, _: Duration| {
        outer_calls += 1;
        let during = exec::read(&file)
            .unwrap()
            .expect("claimed record must remain on disk during callback");
        assert!(!during.detached);
        assert!(during.owned());
        assert!(during.cancel.is_some());
        assert!(during.stop.is_none());

        let reuse = Running::start(&dir, "s1", &made, &mut unreached)
            .err()
            .expect("reuse must be refused Exists");
        assert_eq!(reuse.code, "Exists");
        let busy = settle(&dir, "s1", Some(WORKSPACE), false, &mut unreached).unwrap_err();
        assert_eq!(busy.code, "Busy");

        let mut inner_calls = 0;
        let mut inner_remote = |_: &ExecRecord, _: Duration| {
            inner_calls += 1;
            Outcome::Unknown
        };
        let inner = cancel(&dir, "s1", &file, Duration::from_secs(1), &mut inner_remote).unwrap();
        assert_eq!(
            inner,
            Outcome::Unknown,
            "concurrent cancel during claim without stop handle must not report unconfirmed SIGKILL"
        );
        assert_eq!(inner_calls, 1);
        assert_eq!(exec::read(&file).unwrap().as_ref(), Some(&during));
        Outcome::Unknown
    };
    let out = cancel(&dir, "s1", &file, Duration::from_secs(5), &mut outer_remote).unwrap();
    assert_eq!(outer_calls, 1);
    assert_eq!(out, Outcome::Unknown);
    assert_eq!(
        exec::read(&file).unwrap().as_ref(),
        Some(&original),
        "Unknown must restore original detached record for subsequent cancel"
    );

    let mut followup_calls = 0;
    let mut followup = |_: &ExecRecord, _: Duration| {
        followup_calls += 1;
        Outcome::Cancelled("SIGTERM")
    };
    let final_out = cancel(&dir, "s1", &file, Duration::from_secs(5), &mut followup).unwrap();
    assert_eq!(followup_calls, 1);
    assert_eq!(final_out, Outcome::Cancelled("SIGTERM"));
    assert!(exec::read(&file).unwrap().is_none());

    std::fs::remove_dir_all(dir).unwrap();
}
