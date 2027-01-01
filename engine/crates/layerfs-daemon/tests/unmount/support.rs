//! Bounded process guards and FUSE observations shared by the unmount tests.
use crate::mounted::{mount_entry, Harness};
use layerfs_fuse::session::SessionObserver;
use layerfs_protocol::daemon::WorkspaceToken;
use std::{
    fmt::Debug,
    fs,
    process::{Child, Command as Process, ExitStatus},
    thread,
    time::{Duration, Instant},
};

pub(super) const WAIT: Duration = Duration::from_secs(5);

pub(super) fn before(what: &str, wait: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
pub(super) fn within(what: &str, condition: impl FnMut() -> bool) {
    before(what, WAIT, condition)
}

/// Two consecutive idle observations without a completion between them.
pub(super) fn quiet(harness: &Harness, token: WorkspaceToken) {
    let mut last = None;
    within("connection quiescent", || {
        let now = harness.mount_work(token);
        let settled = now.active == 0 && last == Some(now.completed);
        last = Some(now.completed);
        thread::sleep(Duration::from_millis(10));
        settled
    });
}

/// Keep the original connection's counters past removal from routing.
pub(super) fn session(harness: &Harness, token: WorkspaceToken) -> SessionObserver {
    let observer = harness
        .service
        .observed_kernel(token)
        .unwrap()
        .expect("FUSE session");
    assert_eq!(observer.facts().work.unwrap().retained, 0);
    observer
}

pub(super) fn assert_drained(observer: &SessionObserver) {
    assert!(observer.is_detached());
    within("receive loops joined and request lane drained", || {
        let facts = observer.facts();
        let loops = facts.loops.expect("receive loops");
        let work = facts.work.unwrap();
        assert_eq!(loops.configured, layerfs_fuse::RECEIVE_SLOTS);
        loops.joined == loops.configured && (work.active, work.retained) == (0, 0)
    });
}

/// A bounded description of an original value for an evidence line.
pub(super) fn brief(value: &impl Debug) -> String {
    let mut text = format!("{value:?}");
    let mut end = text.len().min(700);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}
/// Product expectations that did not hold. Reported after every hold is
/// released and every mount is gone, so a deviation leaves its whole evidence.
#[derive(Default)]
pub(super) struct Checks(pub(super) Vec<String>);
impl Checks {
    pub(super) fn that(&mut self, holds: bool, what: impl FnOnce() -> String) {
        if !holds {
            let what = what();
            println!("FORCED_DEVIATION {what}");
            self.0.push(what);
        }
    }
    pub(super) fn done(self, name: &str) {
        assert!(
            self.0.is_empty(),
            "{name}: {} product expectations did not hold: {:#?}",
            self.0.len(),
            self.0
        );
    }
}
/// Never leaves a kernel mount behind: if the test unwinds, one lazy
/// umount(8) launched and reaped by the test detaches what is still there.
pub(super) struct Mounted(pub(super) String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let done = Process::new("umount").arg("-l").arg(&self.0).output();
            println!(
                "FORCED_GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
    }
}
/// The child's exit status, or `None` if it has not exited within `wait`.
pub(super) fn exited(child: &mut Child, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => return None,
        }
    }
}
/// A process that did not end within its bound: kill, then a bounded reap.
pub(super) fn reap(child: &mut Child, what: &str) {
    let _ = child.kill();
    if exited(child, Duration::from_secs(3)).is_none() {
        println!(
            "FORCED_GUARD {what} (pid {}) was killed and is not reaped",
            child.id()
        );
    }
}
/// This mount namespace's whole mount-table row of `directory`.
pub(super) fn row(directory: &str) -> Option<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table
        .lines()
        .rev()
        .find(|line| {
            line.split_once(" - ")
                .is_some_and(|(before, _)| before.split(' ').nth(4) == Some(directory))
        })
        .map(str::to_owned)
}
